//! App state and input handling — the grok-build interaction homage.
//!
//! Enter sends (or queues mid-turn, client-side, unless the persisted busy-Enter
//! preference steers); the accelerated Ctrl+Enter takes the other mode and steers
//! the active turn at its next step boundary — never by cancelling it; Esc is the
//! only interrupt and preserves the draft; Ctrl+C clears a draft, then needs two
//! empty presses to quit; `/` opens the slash menu; Up recalls history on an
//! empty prompt.

use crate::queue_view::{PendingSteer, QueueEditState, QueuedPrompt};
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use unicode_width::UnicodeWidthChar;

use crate::bus::{
    permission_ask_default_sel, AppEvent, Cmd, CtlEvent, PermissionAskOption, PermissionAskReply,
    SessionListItem,
};
use crate::controller::Controller;
use crate::input::Action;
use crate::locale::{Locale, UiSettings};
use crate::runtime::{settings_path, RuntimeConfig};
use crate::theme::Theme;
use crate::transcript::{clamp_str, NoticeLevel, ToolOutput, Transcript};

pub const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(400);
/// How long a two-press chord stays armed between its presses: the `ctrl+c`
/// quit chord and `esc` interrupting a running turn (nothing stops a lone esc
/// from firing on a stray keypress otherwise).
const DOUBLE_PRESS_WINDOW: Duration = Duration::from_millis(1500);

/// A two-press quit chord: `ctrl+c` with an empty draft and `ctrl+q` both
/// arm on the first press and quit on the second inside
/// [`DOUBLE_PRESS_WINDOW`]. The struct carries the press count so a chord
/// that needs more presses later only changes `required`.
#[derive(Clone, Copy)]
struct QuitChord {
    started: Instant,
    presses: u8,
    required: u8,
}
const TIP_TTL: Duration = Duration::from_secs(4);
/// How long the `↥` jump flash keeps the jumped user prompt background-washed
/// before it restores to normal (Martty's issue #103).
pub(crate) const PROMPT_FLASH_TTL: Duration = Duration::from_secs(5);
/// How often the composer cap re-checks the workspace git branch (tick
/// cadence). Catches checkouts made by the agent's shell tool or in another
/// terminal while the session is open.
const GIT_CHECK_INTERVAL: Duration = Duration::from_secs(5);

/// The startup wordmark: two half-block rows, painted verbatim by
/// `Transcript`'s banner cell (spacing is part of the art). Uppercase-free
/// lowercase shapes, small enough to survive an 80-col terminal with the
/// splash margin intact.
const LOGO_ART: [&str; 2] = ["▄▀█ █▄▄ █▄█ █   ▄▀█ █▄▄", "█▀█ █▄█  █  █▄▄ █▀█ █▄█"];

/// Project URL under the startup wordmark.
const SITE_URL: &str = "https://abylab.ai";

/// Build version the startup splash reports (`-V` prints the same number).
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Some terminal layers incorrectly wrap Kitty/CSI-u key reports in
/// bracketed-paste markers. Crossterm then exposes the key bytes as a paste,
/// so recover them only when the *entire* payload is made of CSI-u keys.
fn decode_leaked_csi_u_keys(text: &str) -> Option<Vec<KeyEvent>> {
    if text.is_empty() {
        return None;
    }

    let mut rest = text;
    let mut keys = Vec::new();
    while !rest.is_empty() {
        let encoded = rest.strip_prefix("\u{1b}[")?;
        let end = encoded.find('u')?;
        keys.push(decode_csi_u_key(&encoded[..end])?);
        rest = &encoded[end + 1..];
    }
    Some(keys)
}

fn decode_csi_u_key(params: &str) -> Option<KeyEvent> {
    let mut fields = params.split(';');
    let codepoint = fields.next()?.split(':').next()?.parse::<u32>().ok()?;
    let modifier_and_kind = fields.next();
    // Text-as-codepoints and any other trailing fields are deliberately not
    // recovered: falling back to ordinary paste is safer than guessing.
    if fields.next().is_some() {
        return None;
    }

    let (modifier_mask, kind) = match modifier_and_kind {
        Some(field) => {
            let mut parts = field.split(':');
            let mask = parts.next()?.parse::<u32>().ok()?;
            if mask == 0 {
                return None;
            }
            let kind = match parts.next() {
                None | Some("1") => KeyEventKind::Press,
                Some("2") => KeyEventKind::Repeat,
                Some("3") => KeyEventKind::Release,
                Some(_) => return None,
            };
            if parts.next().is_some() {
                return None;
            }
            (mask - 1, kind)
        }
        None => (0, KeyEventKind::Press),
    };

    let mut modifiers = KeyModifiers::NONE;
    if modifier_mask & 1 != 0 {
        modifiers |= KeyModifiers::SHIFT;
    }
    if modifier_mask & 2 != 0 {
        modifiers |= KeyModifiers::ALT;
    }
    if modifier_mask & 4 != 0 {
        modifiers |= KeyModifiers::CONTROL;
    }
    if modifier_mask & 8 != 0 {
        modifiers |= KeyModifiers::SUPER;
    }
    if modifier_mask & 16 != 0 {
        modifiers |= KeyModifiers::HYPER;
    }
    if modifier_mask & 32 != 0 {
        modifiers |= KeyModifiers::META;
    }

    let ch = char::from_u32(codepoint)?;
    let code = match ch {
        '\u{1b}' => KeyCode::Esc,
        '\r' => KeyCode::Enter,
        '\t' if modifiers.contains(KeyModifiers::SHIFT) => KeyCode::BackTab,
        '\t' => KeyCode::Tab,
        '\u{7f}' => KeyCode::Backspace,
        _ => KeyCode::Char(ch),
    };
    Some(KeyEvent::new_with_kind(code, modifiers, kind))
}

pub struct SlashCommand {
    pub name: &'static str,
    pub usage: &'static str,
    pub desc: &'static str,
}

pub const SLASH_COMMANDS: &[SlashCommand] = &[
    SlashCommand {
        name: "help",
        usage: "/help",
        desc: "show help and tips",
    },
    SlashCommand {
        name: "keys",
        usage: "/keys",
        desc: "keyboard shortcuts",
    },
    SlashCommand {
        name: "new",
        usage: "/new [id]",
        desc: "start a fresh session",
    },
    SlashCommand {
        name: "resume",
        usage: "/resume [id]",
        desc: "resume a durable session from this workspace",
    },
    SlashCommand {
        name: "delete",
        usage: "/delete",
        desc: "permanently delete this session and its saved files",
    },
    SlashCommand {
        name: "compact",
        usage: "/compact",
        desc: "condense older history into a summary",
    },
    SlashCommand {
        name: "goal",
        usage: "/goal [@n] [objective|status|pause|resume|rounds <n|off>|complete|clear]",
        desc: "set or control the long-running goal",
    },
    SlashCommand {
        name: "clear",
        usage: "/clear",
        desc: "clear the scrollback",
    },
    SlashCommand {
        name: "model",
        usage: "/model [id]",
        desc: "switch model · live over ACP",
    },
    SlashCommand {
        name: "effort",
        usage: "/effort [off|low|high|max]",
        desc: "reasoning effort for this session",
    },
    SlashCommand {
        name: "permission",
        usage: "/permission [preset]",
        desc: "permission preset picker · shift+tab cycles",
    },
    SlashCommand {
        name: "image",
        usage: "/image <path|@path> [text]",
        desc: "send a local image (png/jpeg/webp/gif)",
    },
    SlashCommand {
        name: "clip",
        usage: "/clip [text]",
        desc: "attach the clipboard image (macOS/Linux)",
    },
    SlashCommand {
        name: "vim",
        usage: "/vim [on|off]",
        desc: "toggle vim modal editing in the composer",
    },
    SlashCommand {
        name: "theme",
        usage: "/theme [dark|light|id]",
        desc: "toggle mode or switch palette pack",
    },
    SlashCommand {
        name: "status",
        usage: "/status",
        desc: "run state, model and the live usage counters",
    },
    SlashCommand {
        name: "lang",
        usage: "/lang [zh|en]",
        desc: "switch interface language",
    },
    SlashCommand {
        name: "login",
        usage: "/login <apikey>",
        desc: "store the API key in the aby home",
    },
    SlashCommand {
        name: "logout",
        usage: "/logout",
        desc: "remove the stored API key",
    },
    SlashCommand {
        name: "skill",
        usage: "/skill <name> [args]",
        desc: "invoke a skill by name, builtin name or not",
    },
    SlashCommand {
        name: "quit",
        usage: "/quit",
        desc: "exit abylab",
    },
];

pub const MODEL_PRESETS: &[&str] = &["deepseek-flash", "deepseek-v4-pro"];

/// Where the agent reads skills from: the workspace's `.agents/skills`
/// directory, and nowhere else. Kept in step with abycore's discovery root —
/// the dialog points at this path, and the driver is what actually scans it.
const SKILLS_DIR: &str = ".agents/skills";

/// Stock composition presets served by `FetchCatalog` until a host
/// catalog replaces them.
/// The stock permission presets (id, one-line meaning) — the default table
/// `@deepseek-ai/dsh-permission-presets` ships. Shift+Tab cycles them;
/// `/permission <name>` passes any other id through for profiles with a
/// custom preset table (the host validates and lists what it knows).
pub const PERMISSION_PRESETS: &[(&str, &str)] = &[
    ("read-only", "read only — no file writes"),
    (
        "workspace-write",
        "write inside the workspace · wider actions ask for approval",
    ),
    (
        "danger-full-access",
        "full file access · approval prompts off — trusted dirs only",
    ),
];

/// Map common spellings onto the stock preset ids (`full` →
/// `danger-full-access`, `ws` → `workspace-write`, `ro` → `read-only`, …).
pub fn normalize_permission(arg: &str) -> Option<&'static str> {
    match arg.trim().to_ascii_lowercase().as_str() {
        "read-only" | "readonly" | "read" | "ro" => Some("read-only"),
        "workspace-write" | "workspace" | "write" | "ws" | "safe" | "sandbox" => {
            Some("workspace-write")
        }
        "danger-full-access" | "full-access" | "full" | "danger" | "yolo" => {
            Some("danger-full-access")
        }
        _ => None,
    }
}

/// User-facing permission label, mirroring the Web's `displayPermissionPreset`:
/// `danger-full-access` → "Full access"; kebab-case keys are title-cased.
pub fn permission_label(id: &str) -> String {
    if id == "danger-full-access" {
        return "Full access".to_string();
    }
    let kebab = !id.is_empty()
        && id.split('-').all(|seg| {
            !seg.is_empty()
                && seg
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        });
    if !kebab {
        return id.to_string();
    }
    id.split('-')
        .map(|seg| {
            let mut chars = seg.chars();
            match chars.next() {
                Some(f) => f.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// One-line meaning of a stock permission preset in the interface language.
/// Only the three stock ids carry a translation; a custom preset the host
/// reports falls back to the English table (and then to nothing), so the
/// picker never invents a meaning the host didn't list.
pub fn permission_desc(locale: Locale, id: &str) -> Option<&'static str> {
    if locale == Locale::Zh {
        match id {
            "read-only" => return Some("只读 —— 不写文件"),
            "workspace-write" => return Some("只写工作区 · 更大的动作会先征求同意"),
            "danger-full-access" => return Some("完全文件访问 · 关闭审批 —— 仅限信任目录"),
            _ => {}
        }
    }
    PERMISSION_PRESETS
        .iter()
        .find(|(preset, _)| *preset == id)
        .map(|(_, desc)| *desc)
}

use crate::attachment_loader::media_type_for;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    Idle,
    Starting,
    Running,
}

pub use crate::input::composer::ComposerEditor;

/// One endpoint of a mouse selection in chat-layout coordinates: `line`
/// indexes the full wrapped layout (`ChatView::lines`), `col` is a display
/// cell column within the chat pane.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SelPoint {
    pub line: usize,
    pub col: usize,
}

/// In-app mouse selection — the grok-build gesture: drag highlights,
/// releasing the button copies (选中完即 copy). `anchor` is where the drag
/// started; `head` follows the pointer and may precede the anchor.
#[derive(Clone, Copy, Debug)]
pub struct Selection {
    pub anchor: SelPoint,
    pub head: SelPoint,
}

impl Selection {
    /// (start, end) in document order; `end` is inclusive (the cell under
    /// the pointer is part of the selection).
    pub fn ordered(&self) -> (SelPoint, SelPoint) {
        if (self.head.line, self.head.col) < (self.anchor.line, self.anchor.col) {
            (self.head, self.anchor)
        } else {
            (self.anchor, self.head)
        }
    }

    fn is_caret(&self) -> bool {
        self.anchor == self.head
    }
}

/// Composer drag-selection (the same gesture as the chat pane): both
/// endpoints are cells in the input well's text-area coordinates — `(row,
/// col)`, where the drag began and where the pointer is now. The covered char
/// range comes from [`App::input_selection_range`], which treats both endpoint
/// cells as inclusive, so a drag in either direction covers exactly the cells
/// the pointer crossed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct InputSel {
    pub anchor: (usize, usize),
    pub head: (usize, usize),
}

/// Snapshot of the chat pane layout from the last draw — the seam that
/// mouse hit-testing and copy extraction read (grok-build's resolved
/// selection model, scaled way down): pane rect, index of the first
/// visible layout line, and the plain text of every layout line.
/// A thumbnail the terminal should draw over the chat pane (kitty graphics).
pub struct ThumbPlacement {
    pub id: u32,
    pub rect: ratatui::layout::Rect,
    pub data: std::sync::Arc<[u8]>,
}

#[derive(Default)]
pub struct ChatView {
    pub area: ratatui::layout::Rect,
    pub top: usize,
    /// Absolute layout line count for scroll math.
    pub total: usize,
    /// The frame's selection snapshot, **viewport-sized**: plain text of the
    /// layout lines this frame actually showed. Hit-testing and copy
    /// extraction never need more (L25).
    pub lines: Vec<String>,
    /// Per snapshot line (same viewport window), the transcript cell that
    /// owns it (only tool cells claim ownership) — the seam for
    /// click-to-expand.
    pub owners: Vec<Option<usize>>,
    /// Visible image thumbnails, filled by `ui::draw_chat` every frame.
    pub images: Vec<ThumbPlacement>,
}

impl ChatView {
    /// The frame's snapshot text for an absolute layout line — `None`
    /// outside the viewport this frame captured.
    pub fn line_text(&self, line: usize) -> Option<&str> {
        self.lines
            .get(line.checked_sub(self.top)?)
            .map(String::as_str)
    }

    /// The transcript cell owning an absolute layout line — `None` outside
    /// the viewport or for lines no tool cell owns.
    pub fn line_owner(&self, line: usize) -> Option<usize> {
        self.owners
            .get(line.checked_sub(self.top)?)
            .copied()
            .flatten()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PickerKind {
    Model,
    Effort,
    Theme,
    Permission,
    Session,
    Subagent,
    /// `⌥↑`: pick one client-queued prompt to edit in the composer.
    Queue,
}

#[derive(Clone)]
pub struct PickerItem {
    pub id: String,
    pub label: String,
    pub meta: String,
    pub provider: Option<String>,
}

/// Fixed display width of the picker label column — rows pad/truncate to
/// this so the meta column lines up (char-based padding would misalign
/// CJK labels).
pub(crate) const PICKER_LABEL_COL: usize = 30;

/// One `/` menu entry: a builtin [`SlashCommand`] name row, or an argument
/// candidate under one. The command namespace is closed and resolved
/// client-side before a line ever becomes a prompt; host skills are not part
/// of it — they are only listed as `/skill`'s argument candidates.
#[derive(Clone)]
pub struct SlashEntry {
    pub name: String,
    pub usage: String,
    pub desc: String,
    /// Full composer text for an argument candidate. Command-name rows leave
    /// this empty and retain the historical `/name ` tab completion.
    pub completion: Option<String>,
}

#[derive(Clone, serde::Deserialize)]
pub struct ViewOverlay {
    pub title: String,
    pub nodes: Vec<crate::slots::TuiNode>,
    #[serde(skip)]
    pub scroll: usize,
}

/// The clickable todo progress dialog: the full checklist behind the composer
/// cap row's `2/5 完成` chip. Its content is rendered from `App::plan` on every
/// frame, so a live `todo_write` update refreshes an open dialog in place.
pub struct TodoDialog {
    pub scroll: usize,
}

pub struct Picker {
    pub kind: PickerKind,
    pub title: String,
    pub sel: usize,
    pub items: Vec<PickerItem>,
}

pub struct SubagentView {
    pub id: String,
    pub parent: String,
    pub label: String,
    pub running: bool,
    pub transcript: Transcript,
}

/// Overlay for one ACP `session/request_permission` ask.
pub struct PermissionAskOverlay {
    pub session: String,
    pub title: String,
    pub sel: usize,
    pub options: Vec<PermissionAskOption>,
    pub(crate) reply: Option<tokio::sync::oneshot::Sender<PermissionAskReply>>,
}

/// One TUI-local yes/no card. The permission overlay answers the host; this
/// one carries the action Enter performs, so a destructive command can be
/// confirmed without a round trip to the driver.
pub struct ConfirmOverlay {
    pub title: String,
    pub detail: String,
    pub action: ConfirmAction,
    /// 0 = confirm, 1 = cancel. Cancel starts selected: Enter on a freshly
    /// opened card never destroys anything.
    pub sel: usize,
}

/// The actions a [`ConfirmOverlay`] can confirm. One variant today; the card
/// is the shared surface future destructive commands should use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfirmAction {
    DeleteSession,
}

/// Rows a [`ConfirmOverlay`] draws: confirm first, cancel second.
pub const CONFIRM_ROWS: usize = 2;

/// The answer is sent exactly once; dropping the overlay cancels the ask.
pub struct UserQuestionOverlay {
    pub session: String,
    pub question: abylab_backend::UserQuestion,
    pub sel: usize,
    pub selected: Vec<bool>,
    pub custom: String,
    pub(crate) reply:
        Option<tokio::sync::oneshot::Sender<Option<abylab_backend::UserQuestionReply>>>,
}

impl Drop for PermissionAskOverlay {
    fn drop(&mut self) {
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(PermissionAskReply::Cancelled);
        }
    }
}

/// Folded per-session mode state (from the durable event stream — the same
/// facts the Web UI chips read). Cached per workspace so chips and pickers
/// show the last-known values immediately on launch.
#[derive(Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Modes {
    pub plan: bool,
    pub sandbox: Option<String>,
    pub approval: Option<String>,
    pub permission: Option<String>,
    /// Reasoning effort as last requested from this client (`/effort`,
    /// the post-model-pick effort picker); the host doesn't echo one.
    pub effort: Option<String>,
}

/// What one composer submit gesture should do. The policy that picks it lives
/// in [`App::submit_mode`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitMode {
    /// Ship it now as a fresh turn.
    Send,
    /// Queue behind the active turn (the client FIFO).
    Queue,
    /// Steer into the active turn at its next step boundary.
    Steer,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StatusOutcome {
    Done,
    Error(String),
}

#[derive(Debug, Clone, Default)]
struct SubagentStatusMeta {
    outcome: Option<StatusOutcome>,
    /// Cleared from the terminal's OSC 7501 record set once settled and
    /// superseded or acknowledged, while keeping the view in the agent rail.
    cleared: bool,
}

pub struct App {
    pub theme: Theme,
    pub locale: Locale,
    pub palettes: Vec<crate::theme::PalettePack>,
    pub active_palette_id: String,
    /// Palette currently only *previewed* — the theme dialog row or the
    /// `/theme ` slash candidate under the highlight — but not yet confirmed
    /// with Enter. A preview repaints `theme` without touching
    /// `active_palette_id` (or the settings file), so Esc or a moved
    /// highlight reverts to the committed theme.
    theme_preview: Option<String>,
    pub transcript: Transcript,
    pub subagents: Vec<SubagentView>,
    pub active_subagent: Option<String>,
    pub input: ComposerEditor,
    /// Display-cell width of the composer text well from the latest frame.
    pub(crate) composer_wrap_width: usize,
    /// The composer well's screen rect from the latest frame (prompt column
    /// included) — the seam mouse hit-testing reads between frames.
    pub(crate) composer_area: Rect,
    /// Composer drag-selection highlight. Cleared by a click, Esc, and every
    /// text edit (`App::dispatch`).
    pub(crate) input_sel: Option<InputSel>,
    /// A left-button drag that began inside the well is in progress.
    input_selecting: bool,
    /// First text row shown inside the well (the viewport scroll from
    /// `ui::draw_input`), mirrored from the editor's own scroll offset.
    pub(crate) input_top: usize,
    /// Absolute screen cell of the hardware cursor from the latest frame
    /// (the composer well or the elicitation field). `ui::draw` places the
    /// terminal's cursor here via `Frame::set_cursor_position`, and `main`
    /// parks it here again after the kitty image writers move it, so IME
    /// candidate popups anchor at the caret. `None` on frames with no
    /// focused text field, when ratatui hides the cursor.
    pub caret_cell: Option<(u16, u16)>,
    pub state: RunState,
    pub state_note: String,
    /// True when the terminal speaks the kitty graphics protocol: attachment
    /// image thumbnails emit real pixels (set by `main`).
    pub kitty_pixels: bool,
    pub run_started: Option<Instant>,
    pub spinner_idx: usize,
    pub scroll_up: usize, // lines above the bottom; 0 = follow
    /// Mouse selection over the chat pane (drag-to-select, copy on release).
    pub sel: Option<Selection>,
    /// A left-button drag is in progress.
    selecting: bool,
    last_click: Option<(Instant, u16, u16)>,
    /// Filled by `ui::draw_chat` every frame.
    pub chat_view: ChatView,
    /// Agent advertised `loadSession`.
    load_session: bool,
    /// Last ACP `session_info_update` title.
    session_title: Option<String>,
    pub slash_sel: usize,
    pub picker: Option<Picker>,
    /// Rows the open picker actually shows (`h - border`), recorded by
    /// `ui::draw_model_picker` — the page size for picker PageUp/PageDown.
    pub picker_page_rows: usize,
    /// Open `@file` browser menu (grammar + ratatui-explorer in `file_ref`).
    pub file_menu: Option<crate::file_ref::FileMenu>,
    /// Esc-dismissed `@` token tag: the browser stays closed until the
    /// token text changes.
    file_menu_dismissed: Option<String>,
    /// ACP tool permission ask (separate from `/permission` session modes).
    pub permission_ask: Option<PermissionAskOverlay>,
    pending_permission_asks: VecDeque<PermissionAskOverlay>,
    pub user_question: Option<UserQuestionOverlay>,
    pending_user_questions: VecDeque<UserQuestionOverlay>,
    /// TUI-local destructive-action confirmation (`/delete`), drawn as a card.
    pub confirm: Option<ConfirmOverlay>,
    /// Read-only modal rendered from a semantic TuiNode tree. Builtin chrome
    /// such as `/keys` uses this surface.
    pub view_overlay: Option<ViewOverlay>,
    /// Images staged in the composer as inline `[image N]` chips living in
    /// the draft text; editing a token away un-stages its image.
    pub pending_images: crate::attachments::Staged,
    attachment_loader: Option<crate::attachment_loader::Loader>,
    /// Screen rects of the inline chips this frame (hover/cursor preview
    /// hit-testing; recorded by `ui::draw_input`).
    pub att_chips: Vec<(ratatui::layout::Rect, usize)>,
    /// Kitty-graphics placement for the hover-preview popup this frame.
    pub att_thumbs: Vec<ThumbPlacement>,
    /// Chip index under the mouse pointer (grok-style hover preview).
    pub hover_att: Option<usize>,
    /// Attachment id whose preview card is pinned open: staging an image
    /// (`/clip`, ctrl+v, an `@…png` path) pops its preview by itself and it
    /// stays — a caption typed after the chip would otherwise walk the text
    /// cursor off the token and take the card with it. Hovering a chip (or
    /// parking the cursor on one) previews that chip instead; the pin is
    /// dropped with the image itself.
    pub preview_pin: Option<u32>,
    pub modes: Modes,
    /// The permission preset the user last asked for and the host has not
    /// echoed yet. The driver serializes turns — it reads its command channel
    /// only between them — so a switch sent while a turn runs lands at that
    /// turn's end: this records the ask, `shift+tab` steps from it, and the tip
    /// row can say what is waiting on what. It survives an unrelated failure on
    /// purpose, because it is what was asked for, not what the host reports.
    pending_permission: Option<String>,
    /// User-invocable host skills (`available_commands_update`). They never
    /// join the `/` menu — `/skill ` is their one listing surface, and a bare
    /// `/name` line still ships as a prompt the host expands.
    pub skills: Vec<crate::bus::SkillInfo>,
    /// Last advertised composition select (`/agent`).
    /// Last advertised ACP model select (`/model`).
    last_models: Vec<crate::bus::CatalogModel>,
    /// Last advertised session modes (`/permission`, shift+tab).
    /// Last advertised effort catalog for the current model.
    effort_choices: Vec<String>,
    pub tip: Option<(String, Instant)>,
    /// Live todo checklist from the driver's plan snapshots. While set (and no
    /// transient tip is showing) the composer cap row shows the task in
    /// progress plus completed/total — the transcript keeps the full digest.
    pub plan: Option<crate::events::PlanProgress>,
    /// The open todo progress dialog (`App::plan`'s checklist), if any.
    pub todo_dialog: Option<TodoDialog>,
    /// Screen rect of the cap row's clickable progress chip, recorded by
    /// `ui::draw_composer_box` every frame (`None` when it isn't drawn).
    pub(crate) plan_chip: Option<ratatui::layout::Rect>,
    /// The pointer rests on the progress chip: render it as clickable.
    pub(crate) hover_plan_chip: bool,
    /// Screen rect of the cap row's mouse-only `↥` user-prompt jump glyph,
    /// recorded by `ui::draw_composer_box` every frame.
    pub(crate) prompt_jump_btn: Option<ratatui::layout::Rect>,
    /// The pointer rests on the `↥` glyph: brighten it.
    pub(crate) hover_prompt_jump_btn: bool,
    /// Screen rect of the meta row's `↓ N` scroll chip, recorded by the frame
    /// that draws it. `None` while the transcript follows the tail (no chip).
    pub(crate) scroll_btn: Option<ratatui::layout::Rect>,
    /// The pointer rests on the `↓ N` chip: brighten it.
    pub(crate) hover_scroll_btn: bool,
    /// Transcript cell of the user prompt the last `↥` click jumped to; the
    /// next click walks one prompt further back (the oldest wraps around).
    /// In-memory only, and it rides across clicks so jumping resumes where the
    /// previous jump stopped.
    pub(crate) prompt_jump_cell: Option<usize>,
    /// The `↥` jump flash: transcript cell of the prompt just jumped to, with
    /// the instant the wash expires.
    pub(crate) prompt_flash: Option<(usize, Instant)>,
    /// The flashing prompt's line span for the current frame, resolved by
    /// `ui::draw_chat` from the live layout (streaming can move it).
    pub(crate) prompt_flash_lines: Option<(usize, usize)>,
    /// DSH_TUI_KEYDEBUG=1: echo every delivered key event in the tip row.
    key_debug: bool,
    /// Optional vim modal editing for the composer (`/vim`).
    pub vim: crate::input::VimState,
    /// What plain Enter does while busy (read back from `settings.json`); the
    /// accelerated chord always does the other one (harness's `busyEnter`).
    pub enter: crate::locale::EnterBehavior,
    ctrl_c_armed: Option<QuitChord>,
    /// The `ctrl+q` quit chord: first press arms, second quits. Kept apart
    /// from `ctrl_c_armed` so the tip names the key that armed it.
    quit_armed: Option<QuitChord>,
    /// When the first `esc` of an interrupt chord landed. Esc never cancels a
    /// running turn on its own: the first press arms (and says so), a second
    /// inside [`DOUBLE_PRESS_WINDOW`] interrupts. Anything else leaves it to
    /// the window (`tick`) to disarm.
    esc_armed: Option<Instant>,
    /// The queued prompt whose `ctrl+d` in the queue picker already asked: the
    /// id of the armed row, cleared when the highlight moves or the list is
    /// rebuilt without it.
    queue_delete_armed: Option<String>,
    pub session_id: String,
    pub cfg: RuntimeConfig,
    /// Current branch of the workspace checkout, shown after the project path
    /// in the composer cap (`path:branch`). `None` covers a non-repo
    /// workspace, a detached HEAD, and a repo whose HEAD cannot be read.
    pub git_branch: Option<String>,
    /// Last time the workspace git branch was re-checked (tick throttle).
    git_check_at: Instant,
    /// Model explicitly picked this session (`/model`); wins over
    /// `transcript.last_model` in the chip until a turn realizes it.
    pub selected_model: Option<String>,
    /// A real `session/new` or `session/load` has supplied this session id.
    /// Cached session options stay hidden until this becomes true.
    pub session_bound: bool,
    /// Keep the old view until the driver commits a switch. Only one is in flight.
    session_switch: Option<SessionSwitch>,
    pub quit: bool,
    pub queued: usize,
    queue: crate::queue_view::QueueView,
    /// A first prompt was handed to the controller but has not reached the
    /// ACP request task yet. Runtime startup alone does not make a turn busy.
    prompt_pending: bool,
    /// Latest root `TurnEnd` outcome, held until `SessionStatus { running: false }`
    /// settles the whole turn sequence (so multi-round `/goal` runs do not flash
    /// `done` between rounds).
    last_turn_outcome: Option<StatusOutcome>,
    /// Settled root outcome (`done` / `error`) waiting for the user to return
    /// or interact before falling back to `idle`.
    unacked_outcome: Option<StatusOutcome>,
    /// Per-subagent OSC 7501 lifecycle metadata, keyed by `SubagentView::id`.
    subagent_status: HashMap<String, SubagentStatusMeta>,
    pub server_info: Option<String>,
    pub needs_redraw: bool,
}

enum SessionSwitch {
    New,
    Resume(String),
    /// `/delete`: the driver removes the old session's files and binds a
    /// replacement. Settles like `New` — any new id acknowledges it.
    Delete,
}

/// Write `content` to `path` via a unique same-directory temp file and atomic
/// rename so concurrent sessions or crashes cannot leave truncated JSON behind.
fn atomic_write_text(path: &std::path::Path, content: &str) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let Some(dir) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("abylab");
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{name}.tmp.{}.{seq}", std::process::id()));
    if std::fs::write(&tmp, content).is_ok() {
        if std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
}

fn ui_session(event: &crate::events::UiEvent) -> Option<&str> {
    event.session()
}

/// Draft pieces after stripping `[image n]` chips, still in reading order.
pub(crate) enum StagedBlock {
    Text(String),
    Image(crate::attachments::Attachment),
}

/// The text summary of a staged prompt, excluding image payloads.
fn staged_text(staged: &[StagedBlock]) -> String {
    staged
        .iter()
        .filter_map(|block| match block {
            StagedBlock::Text(text) => Some(text.as_str()),
            StagedBlock::Image(_) => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn staged_matches_queue(staged: &[StagedBlock], row: &crate::bus::QueueRow) -> bool {
    let Some(parts) = &row.parts else {
        return staged_text(staged) == row.text
            && staged
                .iter()
                .all(|block| matches!(block, StagedBlock::Text(_)));
    };
    staged.len() == parts.len()
        && staged
            .iter()
            .zip(parts)
            .all(|(block, part)| match (block, part) {
                (
                    StagedBlock::Text(text),
                    abylab_backend::PromptPart::InputText { text: other },
                ) => text == other,
                (
                    StagedBlock::Image(image),
                    abylab_backend::PromptPart::InputImage { media_type, data },
                ) => image.media_type == *media_type && crate::pet::base64(&image.data) == *data,
                _ => false,
            })
}

fn queued_blocks(row: &crate::bus::QueueRow) -> Vec<StagedBlock> {
    use base64::Engine;
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT_IMAGE: AtomicU32 = AtomicU32::new(1_000_000);
    let Some(parts) = &row.parts else {
        return vec![StagedBlock::Text(row.text.clone())];
    };
    parts
        .iter()
        .enumerate()
        .filter_map(|(index, part)| match part {
            abylab_backend::PromptPart::InputText { text } => Some(StagedBlock::Text(text.clone())),
            abylab_backend::PromptPart::InputImage { media_type, data } => {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .ok()?;
                Some(StagedBlock::Image(crate::attachments::Attachment {
                    id: crate::attachments::KITTY_ID_BASE
                        .wrapping_add(NEXT_IMAGE.fetch_add(1, Ordering::Relaxed)),
                    token: format!("[image restored {index}]"),
                    name: format!("queued image {}", index + 1),
                    path: "queued image".into(),
                    media_type: media_type.clone(),
                    data: std::sync::Arc::from(bytes),
                }))
            }
            _ => None,
        })
        .collect()
}

fn token_spans_in(
    buf: &str,
    attachments: &[crate::attachments::Attachment],
) -> Vec<(usize, usize, usize)> {
    let mut spans = Vec::new();
    for (idx, att) in attachments.iter().enumerate() {
        if let Some(byte) = buf.find(&att.token) {
            let start = buf[..byte].chars().count();
            spans.push((start, start + att.token.chars().count(), idx));
        }
    }
    spans.sort_unstable();
    spans
}

/// 8-char id prefix — unique enough in the picker while staying readable;
/// `/resume <prefix>` still matches against the full id.
fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

/// One `/resume` row. The label is the session's human handle — the
/// harness title, else the first real prompt; the meta line carries the id
/// prefix plus age · turns (local logs) or the updated date (ACP rows with
/// no local log).
fn session_picker_row(id: &str, title: Option<&str>, updated_at: Option<&str>) -> PickerItem {
    let short = short_id(id);
    let label = title
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .filter(|s| !s.is_empty())
        .map(|s| clamp_str(&s, PICKER_LABEL_COL))
        .unwrap_or_else(|| short.clone());
    let meta = format!(
        "{short:<8} · {}",
        updated_at
            .and_then(|u| u.get(..10))
            .filter(|d| !d.is_empty())
            .unwrap_or("?"),
    );
    PickerItem {
        id: id.to_string(),
        label,
        meta,
        provider: None,
    }
}

fn unique_session_list_match(
    locale: Locale,
    sessions: &[SessionListItem],
    prefix: &str,
) -> Result<String, String> {
    let matches: Vec<&SessionListItem> = sessions
        .iter()
        .filter(|s| s.id.starts_with(prefix))
        .collect();
    let list_hint = locale.tr("/resume lists them", "/resume 可以看到它们");
    match matches.as_slice() {
        [one] => Ok(one.id.clone()),
        [] => Err(if locale == Locale::Zh {
            format!("没有会话匹配 “{prefix}” —— {list_hint}")
        } else {
            format!("no session matches “{prefix}” — {list_hint}")
        }),
        many => match many.iter().find(|s| s.id == prefix) {
            Some(one) => Ok(one.id.clone()),
            None => Err(if locale == Locale::Zh {
                format!("“{prefix}” 有歧义（{} 个匹配）—— {list_hint}", many.len())
            } else {
                format!(
                    "“{prefix}” is ambiguous ({} matches) — {list_hint}",
                    many.len()
                )
            }),
        },
    }
}

fn trim_staged_blocks(blocks: &mut Vec<StagedBlock>) {
    while matches!(blocks.first(), Some(StagedBlock::Text(t)) if t.trim().is_empty()) {
        blocks.remove(0);
    }
    while matches!(blocks.last(), Some(StagedBlock::Text(t)) if t.trim().is_empty()) {
        blocks.pop();
    }
    if let Some(StagedBlock::Text(t)) = blocks.first_mut() {
        *t = t.trim().to_string();
    }
    if let Some(StagedBlock::Text(t)) = blocks.last_mut() {
        *t = t.trim().to_string();
    }
    blocks.retain(|b| !matches!(b, StagedBlock::Text(t) if t.is_empty()));
}

/// Split a composer draft on inline image chips, preserving 图文交替.
fn split_draft_into_staged_blocks(
    buf: &str,
    attachments: Vec<crate::attachments::Attachment>,
) -> Vec<StagedBlock> {
    let spans = token_spans_in(buf, &attachments);
    let chars: Vec<char> = buf.chars().collect();
    let mut slots: Vec<Option<crate::attachments::Attachment>> =
        attachments.into_iter().map(Some).collect();
    let mut blocks = Vec::new();
    let mut char_i = 0usize;
    for &(start, end, idx) in &spans {
        if start > char_i {
            let text: String = chars[char_i..start.min(chars.len())].iter().collect();
            if !text.is_empty() {
                blocks.push(StagedBlock::Text(text));
            }
        }
        if let Some(att) = slots.get_mut(idx).and_then(Option::take) {
            blocks.push(StagedBlock::Image(att));
        }
        char_i = end.min(chars.len());
    }
    if char_i < chars.len() {
        let text: String = chars[char_i..].iter().collect();
        if !text.is_empty() {
            blocks.push(StagedBlock::Text(text));
        }
    }
    trim_staged_blocks(&mut blocks);
    blocks
}

fn image_part_from(att: &crate::attachments::Attachment) -> crate::bus::ImagePart {
    crate::bus::ImagePart {
        data: crate::pet::base64(&att.data),
        media_type: att.media_type.clone(),
        name: att.name.clone(),
        path: att.path.clone(),
    }
}

/// One-line label for a queued prompt: its first non-blank text line plus a
/// count of the images riding along (Martty's queue rows).
fn queue_prompt_summary(blocks: &[StagedBlock]) -> String {
    let mut text = String::new();
    let mut images = 0usize;
    for block in blocks {
        match block {
            StagedBlock::Text(part) => {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(part);
            }
            StagedBlock::Image(_) => images += 1,
        }
    }
    let line = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim();
    let mut label = clamp_str(line, 48).to_string();
    match (images, label.is_empty()) {
        (0, _) => label,
        (n, true) => format!("[{n} image]"),
        (n, false) => {
            label.push_str(&format!(" [+{n} image]"));
            label
        }
    }
}

fn prompt_blocks_from_staged(staged: &[StagedBlock]) -> Vec<crate::bus::PromptBlock> {
    staged
        .iter()
        .map(|block| match block {
            StagedBlock::Text(text) => crate::bus::PromptBlock::Text(text.clone()),
            StagedBlock::Image(att) => crate::bus::PromptBlock::Image(image_part_from(att)),
        })
        .collect()
}

/// Feed one press into a quit chord (`ctrl+c` on an empty draft, `ctrl+q`).
/// `Some(remaining)` = armed, press that many more times; `None` = the chord
/// completed and the caller quits. A stale arm never counts: the holder
/// re-arms from now instead (both are disarmed by `tick` after
/// [`DOUBLE_PRESS_WINDOW`]).
fn arm_quit_chord(armed: &mut Option<QuitChord>) -> Option<u8> {
    let required = 2;
    let mut chord = armed
        .take()
        .filter(|chord| chord.started.elapsed() <= DOUBLE_PRESS_WINDOW)
        .unwrap_or(QuitChord {
            started: Instant::now(),
            presses: 0,
            required,
        });
    chord.presses += 1;
    if chord.presses >= chord.required {
        return None;
    }
    let remaining = chord.required - chord.presses;
    *armed = Some(chord);
    Some(remaining)
}

impl App {
    pub fn new(theme: Theme, cfg: RuntimeConfig, session_id: String) -> Self {
        let mut palettes = vec![crate::theme::PalettePack::builtin_default()];
        palettes.extend(crate::theme::PalettePack::builtin_gallery());
        let settings = Self::load_settings(&cfg);
        let locale = settings.language;
        let enter = crate::locale::EnterBehavior::from_settings(&settings);
        // The persisted palette pack survives restarts; the appearance mode
        // arrives already resolved (flag > persisted > dark). A fresh install
        // opens on One, dark — the built-in DeepSeek pack stays selectable.
        let active_palette_id = settings
            .palette
            .clone()
            .filter(|id| palettes.iter().any(|pack| &pack.id == id))
            .unwrap_or_else(|| crate::theme::DEFAULT_PACK.into());
        let theme = palettes
            .iter()
            .find(|pack| pack.id == active_palette_id)
            .map(|pack| pack.theme(theme.mode))
            .unwrap_or(theme);
        // Persisted global preferences seed the per-workspace mode chips when
        // this workspace has no cached facts of its own.
        let mut modes = Self::load_modes_cache(&cfg).unwrap_or_default();
        if modes.effort.is_none() {
            modes.effort = settings.effort.clone();
        }
        if modes.permission.is_none() {
            modes.permission = settings.permission.clone();
        }
        // ":branch" after the project path in the composer cap. Seeded once
        // here; `tick` re-checks on a throttle so mid-session checkouts (the
        // agent's shell tool, another terminal) stay in sync.
        let git_branch = crate::ui::head_branch(&cfg.workspace);
        App {
            theme,
            locale,
            palettes,
            active_palette_id,
            theme_preview: None,
            transcript: {
                let mut transcript = Transcript::new(session_id.clone());
                transcript.set_locale(locale);
                transcript
            },
            subagents: Vec::new(),
            active_subagent: None,
            input: ComposerEditor::new(),
            composer_wrap_width: 80,
            composer_area: Rect::default(),
            input_sel: None,
            input_selecting: false,
            input_top: 0,
            caret_cell: None,
            state: RunState::Idle,
            state_note: String::new(),
            kitty_pixels: false,
            run_started: None,
            spinner_idx: 0,
            scroll_up: 0,
            sel: None,
            selecting: false,
            last_click: None,
            chat_view: ChatView::default(),
            load_session: false,
            session_title: None,
            slash_sel: 0,
            picker: None,
            picker_page_rows: 0,
            file_menu: None,
            file_menu_dismissed: None,
            permission_ask: None,
            pending_permission_asks: VecDeque::new(),
            user_question: None,
            pending_user_questions: VecDeque::new(),
            confirm: None,
            view_overlay: None,
            pending_images: crate::attachments::Staged::default(),
            attachment_loader: None,
            att_chips: Vec::new(),
            att_thumbs: Vec::new(),
            hover_att: None,
            preview_pin: None,
            modes,
            skills: Vec::new(),
            last_models: Vec::new(),
            effort_choices: Vec::new(),
            tip: None,
            plan: None,
            todo_dialog: None,
            plan_chip: None,
            hover_plan_chip: false,
            prompt_jump_btn: None,
            hover_prompt_jump_btn: false,
            scroll_btn: None,
            hover_scroll_btn: false,
            prompt_jump_cell: None,
            prompt_flash: None,
            prompt_flash_lines: None,
            key_debug: std::env::var("ABYLAB_KEYDEBUG").is_ok_and(|v| v == "1"),
            vim: crate::input::VimState::default(),
            enter,
            ctrl_c_armed: None,
            quit_armed: None,
            esc_armed: None,
            queue_delete_armed: None,
            session_id,
            cfg,
            git_branch,
            git_check_at: Instant::now(),
            selected_model: None,
            session_bound: true,
            session_switch: None,
            pending_permission: None,
            quit: false,
            queued: 0,
            queue: Default::default(),
            prompt_pending: false,
            last_turn_outcome: None,
            unacked_outcome: None,
            subagent_status: HashMap::new(),
            server_info: None,
            needs_redraw: true,
        }
    }

    pub fn spinner(&self) -> char {
        SPINNER[self.spinner_idx % SPINNER.len()]
    }

    pub fn displayed_transcript(&self) -> &Transcript {
        self.active_subagent
            .as_deref()
            .and_then(|id| self.subagents.iter().find(|view| view.id == id))
            .map(|view| &view.transcript)
            .unwrap_or(&self.transcript)
    }

    fn displayed_transcript_mut(&mut self) -> &mut Transcript {
        if let Some(index) = self
            .active_subagent
            .as_deref()
            .and_then(|id| self.subagents.iter().position(|view| view.id == id))
        {
            return &mut self.subagents[index].transcript;
        }
        &mut self.transcript
    }

    /// Re-detect the workspace git branch for the composer cap label. One
    /// in-process read of `.git/HEAD` (no subprocess), at most every
    /// `GIT_CHECK_INTERVAL`.
    fn refresh_git_branch(&mut self) {
        if self.git_check_at.elapsed() < GIT_CHECK_INTERVAL {
            return;
        }
        self.git_check_at = Instant::now();
        let branch = crate::ui::head_branch(&self.cfg.workspace);
        if branch != self.git_branch {
            self.git_branch = branch;
            self.needs_redraw = true;
        }
    }

    pub fn tick(&mut self) {
        self.poll_attachments();
        if self
            .permission_ask
            .as_ref()
            .is_some_and(|ask| ask.reply.as_ref().is_some_and(|reply| reply.is_closed()))
        {
            self.finish_permission_ask(PermissionAskReply::Cancelled);
        }
        if self
            .user_question
            .as_ref()
            .is_some_and(|ask| ask.reply.as_ref().is_some_and(|reply| reply.is_closed()))
        {
            self.finish_user_question(None);
        }
        // The cap's ":branch" label tracks mid-session checkouts on a
        // throttled cadence.
        self.refresh_git_branch();
        if self.state != RunState::Idle
            || self.transcript.streaming()
            || self
                .subagents
                .iter()
                .any(|view| view.running || view.transcript.streaming())
        {
            self.spinner_idx = self.spinner_idx.wrapping_add(1);
            self.needs_redraw = true;
        }
        if let Some((_, at)) = &self.tip {
            if at.elapsed() > TIP_TTL {
                self.tip = None;
                self.needs_redraw = true;
            }
        }
        // The ↥ jump flash restores the prompt to normal after its few seconds.
        if let Some((_, until)) = &self.prompt_flash {
            if Instant::now() >= *until {
                self.prompt_flash = None;
                self.prompt_flash_lines = None;
                self.needs_redraw = true;
            }
        }
        // disarm expired chords
        if let Some(chord) = self.ctrl_c_armed {
            if chord.started.elapsed() > DOUBLE_PRESS_WINDOW {
                self.ctrl_c_armed = None;
            }
        }
        if let Some(chord) = self.quit_armed {
            if chord.started.elapsed() > DOUBLE_PRESS_WINDOW {
                self.quit_armed = None;
            }
        }
        if self
            .esc_armed
            .is_some_and(|at| at.elapsed() > DOUBLE_PRESS_WINDOW)
        {
            self.esc_armed = None;
        }
    }

    pub fn show_tip(&mut self, text: impl Into<String>) {
        self.tip = Some((text.into(), Instant::now()));
        self.needs_redraw = true;
    }

    /// The band the shell gets once the alternate screen is gone: the session
    /// that was on screen, the command that picks it up again, and the in-app
    /// way to it. The command sits alone on its line, so selecting that line
    /// copies the command and nothing else.
    ///
    /// Four flush-left lines, no blank rows and no colon labels: the band is
    /// the last thing a leaving terminal prints, so it reads as one block
    /// rather than three paragraphs with their own air.
    ///
    /// The id is the one on screen at exit — a `/resume` switch moves it — so a
    /// session entered mid-run is the one named. Both routes need the launch's
    /// workspace and session root: resume from the same directory, or use
    /// `/resume`, which lists exactly the sessions this one can still open.
    pub fn exit_notice(&self) -> String {
        let id = &self.session_id;
        match self.locale {
            Locale::En => format!(
                "abylab · session closed · {id}\nresume it later\n\
                 abylab --session-id {id}\n\
                 or pick it with /resume in the app"
            ),
            Locale::Zh => format!(
                "abylab · 会话已结束 · {id}\n下次继续\n\
                 abylab --session-id {id}\n\
                 或在程序里用 /resume 选择"
            ),
        }
    }

    fn outcome_from_turn_end(
        locale: Locale,
        kind: abylab_backend::TurnStatus,
        error: Option<&str>,
    ) -> Option<StatusOutcome> {
        use abylab_backend::TurnStatus;
        match kind {
            TurnStatus::Completed => Some(StatusOutcome::Done),
            TurnStatus::Interrupted => None,
            TurnStatus::Incomplete => Some(StatusOutcome::Error(
                error
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        locale
                            .tr("Reached output token limit", "输出达到长度上限")
                            .into()
                    }),
            )),
            TurnStatus::Failed | TurnStatus::Error => Some(StatusOutcome::Error(
                error
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| locale.tr("Turn failed", "回合失败").into()),
            )),
        }
    }

    fn acknowledge_program_status(&mut self) {
        self.unacked_outcome = None;
        self.clear_finished_subagent_records();
    }

    fn clear_finished_subagent_records(&mut self) {
        for view in &self.subagents {
            if !view.running && self.blocked_for_subagent(&view.id).is_none() {
                if let Some(meta) = self.subagent_status.get_mut(&view.id) {
                    meta.cleared = true;
                }
            }
        }
    }

    fn is_known_subagent(&self, session: &str) -> bool {
        !session.is_empty()
            && session != self.session_id
            && self.subagents.iter().any(|view| view.id == session)
    }

    fn blocked_for_root(&self) -> Option<(crate::program_status::BlockedKind, String)> {
        self.blocked_for_filter(|session| {
            session.is_empty() || session == self.session_id || !self.is_known_subagent(session)
        })
    }

    fn blocked_for_subagent(
        &self,
        subagent_id: &str,
    ) -> Option<(crate::program_status::BlockedKind, String)> {
        self.blocked_for_filter(|session| session == subagent_id)
    }

    fn blocked_for_filter(
        &self,
        matches_session: impl Fn(&str) -> bool,
    ) -> Option<(crate::program_status::BlockedKind, String)> {
        use crate::program_status::BlockedKind;

        let perm_titles: Vec<&str> = self
            .permission_ask
            .iter()
            .chain(self.pending_permission_asks.iter())
            .filter(|ask| !ask.reply.as_ref().is_some_and(|r| r.is_closed()))
            .filter(|ask| matches_session(&ask.session))
            .map(|ask| ask.title.as_str())
            .collect();
        if let Some(&first) = perm_titles.first() {
            let msg = if perm_titles.len() > 1 {
                format!("{first} (+{})", perm_titles.len() - 1)
            } else {
                first.to_string()
            };
            return Some((BlockedKind::Permission, msg));
        }

        let question_texts: Vec<&str> = self
            .user_question
            .iter()
            .chain(self.pending_user_questions.iter())
            .filter(|ask| !ask.reply.as_ref().is_some_and(|r| r.is_closed()))
            .filter(|ask| matches_session(&ask.session))
            .map(|ask| {
                ask.question
                    .header
                    .as_deref()
                    .filter(|h| !h.trim().is_empty())
                    .unwrap_or(ask.question.question.as_str())
            })
            .collect();
        if let Some(&first) = question_texts.first() {
            let msg = if question_texts.len() > 1 {
                format!("{first} (+{})", question_texts.len() - 1)
            } else {
                first.to_string()
            };
            return Some((BlockedKind::Question, msg));
        }

        None
    }

    fn plan_progress_pct(&self) -> Option<u8> {
        let plan = self.plan.as_ref()?;
        if plan.total == 0 {
            return None;
        }
        let pct = (plan.completed.saturating_mul(100)) / plan.total;
        Some(pct.min(100) as u8)
    }

    fn root_working_message(&self) -> String {
        if !self.state_note.trim().is_empty() {
            return self.state_note.clone();
        }
        if let Some(tool) = self.transcript.active_tool_summary() {
            return tool;
        }
        if let Some(plan) = &self.plan {
            if let Some(active) = plan.active.as_deref().filter(|s| !s.trim().is_empty()) {
                return format!("{}/{} · {}", plan.completed, plan.total, active.trim());
            }
        }
        if self.transcript.is_reasoning() {
            return self.locale.tr("Thinking", "思考中").into();
        }
        if self.transcript.is_responding() {
            return self.locale.tr("Responding", "回复中").into();
        }
        self.locale.tr("Working", "处理中").into()
    }

    fn subagent_record_id(&self, subagent_id: &str) -> Option<String> {
        let mut chain: Vec<&str> = Vec::new();
        let mut current = subagent_id;
        let mut visited = 0usize;
        while current != self.session_id && visited <= self.subagents.len() {
            chain.push(current);
            visited += 1;
            let Some(view) = self.subagents.iter().find(|v| v.id == current) else {
                break;
            };
            if view.parent.is_empty()
                || view.parent == self.session_id
                || view.parent == current
                || chain.contains(&view.parent.as_str())
            {
                break;
            }
            current = view.parent.as_str();
        }
        chain.reverse();
        crate::program_status::build_record_id(&chain)
    }

    /// Pure projection from live TUI state to an OSC 7501 status snapshot
    /// (one root record plus active/recent subagent child records).
    pub fn program_status_snapshot(&self) -> crate::program_status::StatusSnapshot {
        use crate::program_status::{
            BlockedKind, ProgramState, StatusReport, StatusSnapshot, MAX_CHILD_RECORDS,
        };

        let progress = self.plan_progress_pct();
        let root = if let Some((kind, msg)) = self.blocked_for_root() {
            StatusReport::root(ProgramState::Blocked)
                .with_kind(kind)
                .with_progress(progress)
                .with_msg(msg)
        } else if !self.cfg.has_credentials() {
            StatusReport::root(ProgramState::Blocked)
                .with_kind(BlockedKind::Auth)
                .with_msg(
                    self.locale
                        .tr("API key required (/login)", "需要配置 API Key (/login)"),
                )
        } else if self.state == RunState::Running
            || self.prompt_pending
            || (self.state == RunState::Starting && self.prompt_pending)
        {
            StatusReport::root(ProgramState::Working)
                .with_progress(progress)
                .with_msg(self.root_working_message())
        } else if let Some(outcome) = &self.unacked_outcome {
            match outcome {
                StatusOutcome::Done => {
                    let msg = self
                        .session_title
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .map(|t| format!("{} · {}", self.locale.tr("Completed", "已完成"), t))
                        .unwrap_or_else(|| self.locale.tr("Completed", "已完成").into());
                    StatusReport::root(ProgramState::Done).with_msg(msg)
                }
                StatusOutcome::Error(err) => {
                    StatusReport::root(ProgramState::Error).with_msg(err.clone())
                }
            }
        } else {
            StatusReport::root(ProgramState::Idle)
        };

        // Prioritize blocked/running subagents first, then most recent finished
        // subagents up to `MAX_CHILD_RECORDS` (staying well under the spec's
        // 64-record minimum).
        let mut active_children: Vec<StatusReport> = Vec::new();
        let mut finished_children: Vec<StatusReport> = Vec::new();

        for view in &self.subagents {
            let blocked = self.blocked_for_subagent(&view.id);
            let meta = self.subagent_status.get(&view.id);
            if !view.running && blocked.is_none() && meta.is_some_and(|m| m.cleared) {
                continue;
            }
            let Some(record_id) = self.subagent_record_id(&view.id) else {
                continue;
            };
            if let Some((kind, msg)) = blocked {
                active_children.push(
                    StatusReport::child(record_id, ProgramState::Blocked)
                        .with_kind(kind)
                        .with_title(view.label.clone())
                        .with_msg(msg),
                );
            } else if view.running {
                let msg = view
                    .transcript
                    .active_tool_summary()
                    .or_else(|| {
                        view.transcript
                            .is_reasoning()
                            .then(|| self.locale.tr("Thinking", "思考中").to_string())
                    })
                    .or_else(|| {
                        view.transcript
                            .is_responding()
                            .then(|| self.locale.tr("Responding", "回复中").to_string())
                    })
                    .unwrap_or_else(|| self.locale.tr("Working", "处理中").to_string());
                active_children.push(
                    StatusReport::child(record_id, ProgramState::Working)
                        .with_title(view.label.clone())
                        .with_msg(msg),
                );
            } else {
                let report = match meta.and_then(|m| m.outcome.as_ref()) {
                    Some(StatusOutcome::Error(err)) => {
                        StatusReport::child(record_id, ProgramState::Error)
                            .with_title(view.label.clone())
                            .with_msg(err.clone())
                    }
                    _ => StatusReport::child(record_id, ProgramState::Done)
                        .with_title(view.label.clone())
                        .with_msg(self.locale.tr("Completed", "已完成")),
                };
                finished_children.push(report);
            }
        }

        let mut children = active_children;
        if children.len() < MAX_CHILD_RECORDS {
            let room = MAX_CHILD_RECORDS - children.len();
            let start = finished_children.len().saturating_sub(room);
            children.extend(finished_children.drain(start..));
        } else {
            children.truncate(MAX_CHILD_RECORDS);
        }

        StatusSnapshot { root, children }
    }

    /// The startup splash: the ASCII wordmark, the project URL and the launch
    /// facts — build version, working directory, permission preset and model —
    /// painted once per run at the top of the timeline (see `main`). `/new`
    /// keeps the timeline to the usage hint: the mark (and the facts it
    /// reports) belongs to the launch, not to every session the client opens.
    pub fn push_banner(&mut self) {
        let facts = vec![
            (
                self.locale.tr("version", "版本").to_string(),
                VERSION.to_string(),
            ),
            (
                self.locale.tr("cwd", "工作目录").to_string(),
                self.cfg.workspace.clone(),
            ),
            (
                self.locale.tr("permission", "权限").to_string(),
                self.current_permission().to_string(),
            ),
            (
                self.locale.tr("model", "模型").to_string(),
                self.model_fact(),
            ),
        ];
        self.transcript.push_banner(
            LOGO_ART.iter().map(|row| (*row).to_string()).collect(),
            SITE_URL.to_string(),
            facts,
        );
    }

    /// The splash's model value: the model id, with the requested reasoning
    /// effort riding along when the session has one.
    fn model_fact(&self) -> String {
        match self.modes.effort.as_deref().filter(|e| !e.is_empty()) {
            Some(effort) => format!(
                "{} · {} {effort}",
                self.cfg.model,
                self.locale.tr("effort", "推理强度")
            ),
            None => self.cfg.model.clone(),
        }
    }

    fn activate_palette(&mut self, id: &str) {
        if !self.palettes.iter().any(|p| p.id == id) {
            return;
        }
        // A commit (Enter, or `/theme <pack>`) supersedes any preview still
        // on screen — the row it painted *is* the committed pack now.
        self.theme_preview = None;
        self.active_palette_id = id.to_string();
        self.sync_theme_from_active();
        self.save_settings();
        self.show_tip(format!(
            "{}: {} {}",
            self.locale.tr("theme", "主题"),
            self.active_palette_id,
            self.theme.mode.as_str()
        ));
    }

    fn select_palette(&mut self, id: &str) {
        self.activate_palette(id);
    }

    fn sync_theme_from_active(&mut self) {
        let mode = self.theme.mode;
        if let Some(pack) = self
            .palettes
            .iter()
            .find(|p| p.id == self.active_palette_id)
        {
            self.theme = pack.theme(mode);
        }
    }

    /// Arrows over the theme dialog rows (or the `/theme ` slash candidates)
    /// only *preview*: the committed palette stays `active_palette_id` until
    /// Enter, and nothing is written to settings. Esc or a moved highlight
    /// restores the committed theme.
    fn preview_palette(&mut self, id: &str) {
        if self.active_palette_id == id {
            // Highlight back on the committed pack — nothing to preview.
            self.clear_theme_preview();
            return;
        }
        let Some(pack) = self.palettes.iter().find(|pack| pack.id == id) else {
            return;
        };
        let mode = self.theme.mode;
        self.theme = pack.theme(mode);
        self.theme_preview = Some(id.to_string());
        self.needs_redraw = true;
    }

    /// Drop a preview and repaint the committed theme.
    fn clear_theme_preview(&mut self) {
        if self.theme_preview.take().is_some() {
            self.sync_theme_from_active();
            self.needs_redraw = true;
        }
    }

    /// The open theme dialog paints the row under its highlight.
    fn preview_picker_theme(&mut self) {
        let Some(id) = self.picker.as_ref().and_then(|picker| {
            (picker.kind == PickerKind::Theme)
                .then(|| picker.items.get(picker.sel))
                .flatten()
                .map(|item| item.id.clone())
        }) else {
            return;
        };
        self.preview_palette(&id);
    }

    /// The open `/theme ` candidate popup previews the palette the highlight
    /// just landed on (the dark/light rows never name a pack).
    fn preview_slash_theme(&mut self) {
        if let Some(id) = self.slash_theme_candidate() {
            self.preview_palette(&id);
        }
    }

    /// The palette candidate under the open `/theme ` popup highlight, if
    /// that row names a registered pack.
    fn slash_theme_candidate(&self) -> Option<String> {
        let matches = self.slash_matches();
        let entry = matches.get(self.slash_sel.min(matches.len().checked_sub(1)?))?;
        if entry.name != "theme" {
            return None;
        }
        let id = entry
            .completion
            .as_deref()
            .and_then(|completion| completion.strip_prefix("/theme "))?;
        self.palettes
            .iter()
            .any(|pack| pack.id == id)
            .then(|| id.to_string())
    }

    /// A preview only lives while its row is still highlighted: Esc, a closed
    /// list, a moved highlight or an edited draft all land here and revert to
    /// the committed theme, so a preview never sticks.
    fn reconcile_theme_preview(&mut self) {
        let Some(preview) = self.theme_preview.clone() else {
            return;
        };
        let still_highlighted = self.picker.as_ref().is_some_and(|picker| {
            picker.kind == PickerKind::Theme
                && picker
                    .items
                    .get(picker.sel)
                    .is_some_and(|item| item.id == preview)
        }) || self.slash_theme_candidate().as_deref()
            == Some(preview.as_str());
        if !still_highlighted {
            self.clear_theme_preview();
        }
    }

    fn apply_theme_arg(&mut self, arg: &str) {
        match arg {
            "" => self.open_theme_picker(),
            "dark" => {
                self.theme = self.theme.with_mode(crate::theme::Mode::Dark);
                self.save_settings();
                self.show_tip(format!(
                    "{}: {} dark",
                    self.locale.tr("theme", "主题"),
                    self.active_palette_id
                ));
            }
            "light" => {
                self.theme = self.theme.with_mode(crate::theme::Mode::Light);
                self.save_settings();
                self.show_tip(format!(
                    "{}: {} light",
                    self.locale.tr("theme", "主题"),
                    self.active_palette_id
                ));
            }
            id => {
                if self.palettes.iter().any(|p| p.id == id) {
                    self.select_palette(id);
                } else {
                    let unknown = self.locale.tr("unknown palette", "未知主题包");
                    self.show_tip(format!("{unknown}: {id}"));
                    self.transcript
                        .push_notice(NoticeLevel::Warn, format!("{unknown} `{id}`"));
                }
            }
        }
    }

    fn open_theme_picker(&mut self) {
        let items = self
            .palettes
            .iter()
            .map(|pack| PickerItem {
                id: pack.id.clone(),
                label: pack.label.clone(),
                meta: pack.id.clone(),
                provider: None,
            })
            .collect::<Vec<_>>();
        let sel = items
            .iter()
            .position(|item| item.id == self.active_palette_id)
            .unwrap_or(0);
        self.picker = Some(Picker {
            kind: PickerKind::Theme,
            title: self
                .locale
                .tr(
                    " theme · ↑↓ preview · enter apply · esc close · ctrl+t dark/light ",
                    " 主题 · ↑↓ 预览 · enter 应用 · esc 关闭 · ctrl+t 切换明暗 ",
                )
                .into(),
            sel,
            items,
        });
    }

    /// The `/` command menu owns the band above the composer while it has
    /// rows to show — the `@` browser never opens underneath it.
    pub(crate) fn slash_completion_open(&self) -> bool {
        !self.slash_matches().is_empty()
    }

    pub fn slash_matches(&self) -> Vec<SlashEntry> {
        if !self.input.buf().starts_with('/') {
            return Vec::new();
        }
        if let Some((name, arg)) = self.input.buf()[1..].split_once(' ') {
            return self.slash_argument_matches(name, arg);
        }
        let prefix = &self.input.buf()[1..];
        // Builtins only. Skills stay out of this list: `/` is the command
        // namespace, and a catalog of arbitrary user-chosen names would bury
        // it. The same skills list under the one command that runs them,
        // `/skill `.
        let mut out: Vec<SlashEntry> = SLASH_COMMANDS
            .iter()
            .filter(|c| c.name.starts_with(prefix))
            .map(|c| SlashEntry {
                name: c.name.to_string(),
                usage: c.usage.to_string(),
                desc: self.locale.command_desc(c.name, c.desc).to_string(),
                completion: None,
            })
            .collect();
        // An exact command must win over a longer name sharing its prefix.
        out.sort_by_key(|entry| entry.name != prefix);
        out
    }

    fn slash_argument_matches(&self, name: &str, arg: &str) -> Vec<SlashEntry> {
        let prefix = arg.trim_start();
        if prefix.contains(char::is_whitespace) {
            return Vec::new();
        }

        self.builtin_argument_options(name)
            .into_iter()
            .filter(|(value, _, _)| value.starts_with(prefix))
            .map(|(value, label, desc)| SlashEntry {
                name: name.to_string(),
                usage: label,
                desc,
                completion: Some(format!("/{name} {value}")),
            })
            .collect()
    }

    fn builtin_argument_options(&self, name: &str) -> Vec<(String, String, String)> {
        let plain =
            |value: &str, desc: &str| (value.to_string(), value.to_string(), desc.to_string());
        match name {
            "model" => {
                if !self.last_models.is_empty() {
                    return self
                        .last_models
                        .iter()
                        .map(|model| (model.id.clone(), model.name.clone(), model.provider.clone()))
                        .collect();
                }
                let mut ids = MODEL_PRESETS
                    .iter()
                    .map(|value| (*value).to_string())
                    .collect::<Vec<_>>();
                if !ids.iter().any(|id| id == &self.cfg.model) {
                    ids.insert(0, self.cfg.model.clone());
                }
                ids.into_iter()
                    .map(|id| (id.clone(), id, String::new()))
                    .collect()
            }
            "effort" if !self.effort_choices.is_empty() => self
                .effort_choices
                .iter()
                .map(|effort| (effort.clone(), effort.clone(), String::new()))
                .collect(),
            "effort" => vec![
                plain(
                    "off",
                    self.locale.tr("disable extended reasoning", "关闭扩展推理"),
                ),
                plain("low", self.locale.tr("low reasoning effort", "低推理强度")),
                plain(
                    "high",
                    self.locale.tr("high reasoning effort", "高推理强度"),
                ),
                plain(
                    "max",
                    self.locale.tr("maximum reasoning effort", "最高推理强度"),
                ),
            ],
            "permission" => PERMISSION_PRESETS
                .iter()
                .map(|(id, _)| plain(id, permission_desc(self.locale, id).unwrap_or_default()))
                .collect(),
            "theme" => {
                let mut choices = vec![
                    plain("dark", self.locale.tr("dark appearance", "深色外观")),
                    plain("light", self.locale.tr("light appearance", "浅色外观")),
                ];
                choices.extend(self.palettes.iter().map(|palette| {
                    (
                        palette.id.clone(),
                        palette.label.clone(),
                        self.locale.tr("palette pack", "主题包").to_string(),
                    )
                }));
                choices
            }
            "lang" => vec![plain("zh", "中文"), plain("en", "English")],
            // A skill is what `/skill` takes. The list follows the typed
            // prefix, and the same description the menu and the model's index
            // show rides along as the row's second column.
            "skill" => self
                .skills
                .iter()
                .map(|skill| {
                    let label = match &skill.input_hint {
                        Some(hint) => format!("{} {hint}", skill.name),
                        None => skill.name.clone(),
                    };
                    (skill.name.clone(), label, skill.description.clone())
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Whether a `/skill` argument candidate names a skill that declares an
    /// argument placeholder. Those open a form — the line completes and waits
    /// for the argument — instead of running on the bare name.
    fn skill_candidate_awaits_args(&self, entry: &SlashEntry) -> bool {
        let Some(value) = entry
            .completion
            .as_deref()
            .and_then(|completion| completion.rsplit(' ').next())
        else {
            return false;
        };
        self.skills
            .iter()
            .any(|skill| skill.name == value && skill.input_hint.is_some())
    }

    pub fn handle(&mut self, ev: AppEvent, ctl: &Controller) {
        let modes_before = self.modes.clone();
        let model_before = self.cfg.model.clone();
        self.handle_inner(ev, ctl);
        if let Some(loader) = &mut self.attachment_loader {
            loader.sync(&self.session_id, self.input.revision());
        }
        // A previewed palette never sticks: after every event, one that is no
        // longer under a highlight reverts the painter to the committed theme.
        self.reconcile_theme_preview();
        // Persist mode-fact changes (chips survive restarts — the cache is
        // the landing state's source of truth until the host reports).
        if self.modes != modes_before {
            self.save_modes_cache();
        }
        // Durable preferences track the live facts: a host-confirmed
        // permission/effort switch or model bind survives restarts.
        if self.modes != modes_before || self.cfg.model != model_before {
            self.save_settings();
        }
        // A turn ran on the picked model → the stream is the truth again.
        if self.selected_model.is_some()
            && self.selected_model.as_deref() == self.transcript.last_model.as_deref()
        {
            self.selected_model = None;
        }
    }

    fn handle_inner(&mut self, ev: AppEvent, ctl: &Controller) {
        match ev {
            AppEvent::Terminate => {
                self.quit = true;
            }
            AppEvent::Term(term) => self.handle_term(term, ctl),
            AppEvent::Ui(ui) => {
                // The turn that a queued prompt waited behind has ended: hand
                // the FIFO head to the driver. Read the fact before `apply_ui`
                // folds it (the fold clears the run state).
                let idle = matches!(
                    &ui,
                    crate::events::UiEvent::SessionStatus { session, running: false }
                        if *session == self.session_id
                );
                self.apply_ui(ui);
                let _ = idle;
            }
            AppEvent::RuntimeStderr(_line) => {
                // kept in proto's tail buffer for diagnostics; stay quiet here
            }
            AppEvent::RuntimeExited(code) => {
                self.session_switch = None;
                self.prompt_pending = false;
                // The runtime is gone and so is the queue's chance to be sent:
                // its echoes leave the timeline with it, exactly as a deleted
                // item does (they were never delivered). One item at a time:
                // `withdraw_prompt_echo` remaps the cells of the items still
                // queued behind it, which a single flattened pass cannot do
                // (their echoes are not one contiguous run).
                while let Some(prompt) = self.queue.rows.pop_front() {
                    self.withdraw_prompt_echo(&prompt.cells);
                }
                self.queued = 0;
                self.queue.edit = None;
                self.queue.steering.clear();
                if self.state != RunState::Idle {
                    self.state = RunState::Idle;
                    self.run_started = None;
                }
                if let Some(c) = code {
                    if c != 0 {
                        self.transcript.push_notice(
                            NoticeLevel::Warn,
                            format!(
                                "{} ({c}) — {}",
                                self.locale
                                    .tr("runtime exited with code", "运行时退出，代码"),
                                self.locale
                                    .tr("the next prompt restarts it", "下一条消息会重新拉起")
                            ),
                        );
                    }
                }
                self.needs_redraw = true;
            }
            AppEvent::Ctl(ctl_ev) => {
                match ctl_ev {
                    CtlEvent::Starting { .. } => {
                        self.state = RunState::Starting;
                        self.run_started = Some(Instant::now());
                        self.state_note =
                            self.locale.tr("starting runtime", "正在启动运行时").into();
                    }
                    CtlEvent::Ready { server } => {
                        self.server_info = Some(server.clone());
                        if !self.prompt_pending {
                            self.state = RunState::Idle;
                            self.run_started = None;
                            self.state_note.clear();
                        }
                    }
                    CtlEvent::PromptQueued { .. } => {
                        // The driver picked a prompt up: the turn is running.
                        // Queued items in the client's FIFO are dispatched on
                        // the idle status, not here.
                        self.prompt_pending = false;
                        if self.state == RunState::Starting {
                            self.state = RunState::Running;
                        }
                        self.state_note.clear();
                    }
                    CtlEvent::SteerSettled {
                        message_id,
                        deferred,
                    } => {
                        if let Some(pending) = self.queue.rejected(message_id, deferred) {
                            self.transcript.mark_prompt_queued(&pending.cells);
                            let blocks = pending.blocks;
                            let text = staged_text(&blocks);
                            let wire = prompt_blocks_from_staged(&blocks);
                            self.enqueue_prompt(message_id, blocks, pending.cells);
                            self.send_queued_wire(message_id, text, wire, ctl);
                            self.show_tip(self.locale.tr(
                                "agent deferred Send Now — queued after the active turn",
                                "Agent 推迟了立即发送 —— 已排到本轮之后",
                            ));
                        }
                    }
                    CtlEvent::Queue { session_id, items } => {
                        if session_id == self.session_id {
                            self.fold_queue(items);
                        }
                    }
                    CtlEvent::QueueClaimed { item_id } => self.claim_queue_row(item_id),
                    CtlEvent::QueueRemoved { item_id } => self.remove_queue_row(item_id),
                    CtlEvent::SteerAdmitted { message_ids } => {
                        // The agent drained its inbox: those messages are in the
                        // transcript now, so their rows stop being pending.
                        for message_id in message_ids {
                            if let Some(pending) = self.queue.steering.remove(&message_id) {
                                self.transcript.mark_prompt_delivered(&pending.cells);
                            }
                        }
                    }
                    CtlEvent::Error(err) => {
                        self.prompt_pending = false;
                        self.state = RunState::Idle;
                        self.run_started = None;
                        self.last_turn_outcome = None;
                        self.unacked_outcome = Some(StatusOutcome::Error(err.clone()));
                        self.transcript.push_notice(NoticeLevel::Error, err);
                    }
                    // An advisory is not a failure: nothing about the run state
                    // changes, the line is just painted quieter than an error.
                    CtlEvent::Warning(note) => {
                        self.transcript.push_notice(NoticeLevel::Warn, note);
                    }
                    CtlEvent::CancelRequested => {
                        self.state_note = self.locale.tr("cancelling", "正在取消").into();
                        self.transcript.cancel_open_work();
                    }
                    CtlEvent::Interrupted => {
                        self.prompt_pending = false;
                        self.state = RunState::Idle;
                        self.run_started = None;
                        self.state_note.clear();
                        // OSC 7501: user interrupt reports `idle`, never `done`/`error`.
                        self.last_turn_outcome = None;
                        self.unacked_outcome = None;
                        self.clear_finished_subagent_records();
                        self.transcript.cancel_open_work();
                        self.transcript.push_notice(
                            NoticeLevel::Warn,
                            self.locale
                                .tr("interrupted — turn cancelled", "已中断 —— 本轮已取消")
                                .into(),
                        );
                    }
                    CtlEvent::Skills { skills } => {
                        self.skills = skills;
                    }
                    CtlEvent::Catalog { models } => {
                        if !models.is_empty() {
                            self.last_models = models.clone();
                        }
                        if let Some(picker) = &mut self.picker {
                            match picker.kind {
                                PickerKind::Model if !models.is_empty() => {
                                    let current = self.cfg.model.clone();
                                    let current_provider = self.cfg.provider.clone();
                                    picker.items = models
                                        .into_iter()
                                        .map(|m| PickerItem {
                                            id: m.id.clone(),
                                            label: m.id,
                                            meta: format!(
                                                "{} · {}{}",
                                                m.provider,
                                                m.name,
                                                if m.vision { " · vision" } else { "" }
                                            ),
                                            provider: Some(m.provider),
                                        })
                                        .collect();
                                    picker.sel = picker
                                        .items
                                        .iter()
                                        .position(|i| {
                                            i.id == current
                                                && i.provider.as_deref()
                                                    == Some(current_provider.as_str())
                                        })
                                        .unwrap_or(0);
                                }
                                _ => {}
                            }
                        }
                    }
                    CtlEvent::Efforts { efforts, default } => {
                        if !efforts.is_empty() {
                            self.effort_choices = efforts.clone();
                        }
                        self.open_effort_picker(efforts, default);
                    }
                    CtlEvent::TuiOpDone(desc) => {
                        self.transcript.push_notice(NoticeLevel::Info, desc);
                    }
                    CtlEvent::TuiOpFailed(desc) => {
                        self.transcript.push_notice(NoticeLevel::Warn, desc);
                    }
                    CtlEvent::SessionSwitchFailed(desc) => {
                        self.session_switch = None;
                        self.transcript.push_notice(NoticeLevel::Warn, desc);
                    }
                    CtlEvent::AgentCaps { load_session } => {
                        self.load_session = load_session;
                    }
                    CtlEvent::SessionBound {
                        session_id,
                        notice,
                        model,
                        effort,
                    } => {
                        let switched = match &self.session_switch {
                            Some(SessionSwitch::New | SessionSwitch::Delete) => {
                                self.session_id != session_id
                            }
                            Some(SessionSwitch::Resume(target)) => *target == session_id,
                            None => false,
                        };
                        if switched || (self.session_bound && self.session_id != session_id) {
                            self.session_switch = None;
                            self.reset_session_ui();
                        } else if self.session_id != session_id {
                            // Initial binding keeps already reported mode facts.
                            self.reset_subagent_views();
                        }
                        self.session_id = session_id.clone();
                        self.transcript.set_root_session(session_id);
                        self.session_bound = true;
                        // The driver is the source of truth for the bound
                        // session's model: a resumed session keeps its stored
                        // model, and a rejected /model never moves this row.
                        if let Some(model) = model {
                            self.cfg.model = model;
                            if self.selected_model.as_deref() != Some(self.cfg.model.as_str()) {
                                self.selected_model = None;
                            }
                        }
                        if let Some(effort) = effort {
                            self.modes.effort = Some(effort);
                        }
                        // A bound session owns the view: a resumed session's
                        // replayed history would sit under the welcome hero.
                        if let Some(notice) = notice {
                            self.transcript.push_notice(NoticeLevel::Info, notice);
                        }
                        ctl.send(Cmd::FetchSkills);
                    }
                    CtlEvent::SessionList { sessions, prefix } => {
                        self.on_acp_session_list(sessions, prefix, ctl);
                    }
                }
                self.needs_redraw = true;
            }
            AppEvent::PermissionAsk {
                session,
                title,
                options,
                reply,
            } => {
                self.open_permission_ask(session, title, options, reply);
            }
            AppEvent::UserQuestion {
                session,
                question,
                reply,
            } => {
                if reply.is_closed() {
                    return;
                }
                if self
                    .user_question
                    .as_ref()
                    .is_some_and(|ask| ask.reply.as_ref().is_some_and(|reply| reply.is_closed()))
                {
                    self.finish_user_question(None);
                }
                let ask = UserQuestionOverlay {
                    session,
                    selected: vec![false; question.options.len()],
                    sel: 0,
                    custom: String::new(),
                    question,
                    reply: Some(reply),
                };
                if self.user_question.is_some() {
                    self.pending_user_questions.push_back(ask);
                } else {
                    self.user_question = Some(ask);
                }
                self.needs_redraw = true;
            }
        }
    }

    /// Fold one decoded protocol fact into both client chrome and transcript.
    /// Direct ACP facts and JSON-RPC notifications must take the same path.
    fn apply_ui(&mut self, ui: crate::events::UiEvent) {
        use crate::events::UiEvent as E;
        if let E::SubagentStarted {
            parent,
            child,
            label,
        } = &ui
        {
            if !self.subagents.iter().any(|view| view.id == *child) {
                let fallback = format!(
                    "{} {}",
                    self.locale.tr("subagent", "子代理"),
                    self.subagents.len() + 1
                );
                let mut transcript = Transcript::new(child.clone());
                transcript.set_locale(self.locale);
                self.subagents.push(SubagentView {
                    id: child.clone(),
                    parent: parent.clone(),
                    label: label.clone().unwrap_or(fallback),
                    running: true,
                    transcript,
                });
            }
            self.subagent_status
                .insert(child.clone(), SubagentStatusMeta::default());
            if parent == &self.session_id {
                self.transcript.apply(ui);
            } else if let Some(view) = self.subagents.iter_mut().find(|view| view.id == *parent) {
                view.transcript.apply(ui);
            }
            self.needs_redraw = true;
            return;
        }

        if let E::SubagentFinished { child } = &ui {
            let parent = self
                .subagents
                .iter_mut()
                .find(|view| view.id == *child)
                .map(|view| {
                    view.running = false;
                    view.parent.clone()
                });
            let meta = self.subagent_status.entry(child.clone()).or_default();
            if meta.outcome.is_none() {
                meta.outcome = Some(StatusOutcome::Done);
            }
            if parent.as_deref() == Some(self.session_id.as_str()) {
                self.transcript.apply(ui);
            } else if let Some(parent) = parent {
                if let Some(view) = self.subagents.iter_mut().find(|view| view.id == parent) {
                    view.transcript.apply(ui);
                }
            }
            self.needs_redraw = true;
            return;
        }

        if let Some(session) = ui_session(&ui) {
            if session != self.session_id {
                if let Some(view) = self.subagents.iter_mut().find(|view| view.id == session) {
                    match &ui {
                        E::TurnStart { .. } | E::SessionStatus { running: true, .. } => {
                            view.running = true;
                            self.subagent_status
                                .insert(session.to_string(), SubagentStatusMeta::default());
                        }
                        E::TurnEnd { kind, error, .. } => {
                            let meta = self.subagent_status.entry(session.to_string()).or_default();
                            meta.outcome =
                                Self::outcome_from_turn_end(self.locale, *kind, error.as_deref());
                        }
                        _ => {}
                    }
                    view.transcript.apply(ui);
                    self.needs_redraw = true;
                    return;
                }
            }
        }

        let mut apply_to_transcript = true;
        match &ui {
            // `UserMessage` is emitted by session/load replay. Mirror each
            // restored prompt into the composer's session-scoped recall ring
            // as well as painting it in the transcript. Empty text represents
            // an image-only prompt, which cannot be usefully recalled without
            // its attachment.
            E::UserMessage { session, text } if *session == self.session_id && !text.is_empty() => {
                self.input.history.push(text.clone());
            }
            E::PlanMode { session, active } if *session == self.session_id => {
                if self.modes.plan == *active {
                    apply_to_transcript = false;
                } else {
                    self.modes.plan = *active;
                }
            }
            // The permission facts fold the meta row's chips and stop there: a
            // switch is confirmed by the chip itself (the label brightens under
            // full access), so echoing the same facts into the timeline would
            // only repeat the composer chrome.
            E::SandboxMode { session, mode } if *session == self.session_id => {
                self.modes.sandbox = Some(mode.clone());
                apply_to_transcript = false;
            }
            E::ApprovalPolicy { session, policy } if *session == self.session_id => {
                self.modes.approval = Some(policy.clone());
                apply_to_transcript = false;
            }
            E::PermissionPreset { session, preset } if *session == self.session_id => {
                self.modes.permission = Some(preset.clone());
                // The request is only spent by the echo of the preset it asked
                // for. A host that answers an earlier request first (the driver
                // applies queued switches in order) would otherwise drop a newer
                // one on the floor, and `shift+tab` would step from the chip.
                if self.pending_permission.as_deref() == Some(preset.as_str()) {
                    self.pending_permission = None;
                }
                apply_to_transcript = false;
            }
            E::SessionTitle { session, title } if *session == self.session_id => {
                self.session_title = Some(title.clone());
            }
            E::Plan { session, .. } if *session == self.session_id => {
                // The driver sends one snapshot per committed todo_write; an
                // empty checklist clears the composer's todo line with it, and
                // an open progress dialog has nothing left to show.
                self.plan = ui.plan_progress();
                if self.plan.is_none() {
                    self.todo_dialog = None;
                }
            }
            E::TurnStart { session, .. } if *session == self.session_id => {
                self.last_turn_outcome = None;
                self.unacked_outcome = None;
            }
            E::TurnEnd {
                session,
                kind,
                error,
                ..
            } if *session == self.session_id => {
                self.last_turn_outcome =
                    Self::outcome_from_turn_end(self.locale, *kind, error.as_deref());
            }
            _ => {}
        }

        if let E::SessionStatus { session, running } = &ui {
            if *session == self.session_id {
                self.state = if *running {
                    RunState::Running
                } else {
                    RunState::Idle
                };
                if *running {
                    self.unacked_outcome = None;
                    if self.run_started.is_none() {
                        self.run_started = Some(Instant::now());
                    }
                } else {
                    self.prompt_pending = false;
                    self.run_started = None;
                    self.state_note.clear();
                    let settled = self.last_turn_outcome.take();
                    if self.queued == 0 {
                        // Promote the settled turn outcome (`done` / `error`)
                        // once no queued follow-ups or goal rounds remain, and
                        // clear finished subagent child records so only active
                        // background workers remain alongside root.
                        self.unacked_outcome = settled;
                        self.clear_finished_subagent_records();
                    }
                    // A background child may still be waiting for an answer
                    // after the parent turn becomes idle.
                    if !self.subagents.iter().any(|view| view.running) {
                        self.user_question = None;
                        self.pending_user_questions.clear();
                    }
                }
            }
        }
        if apply_to_transcript {
            self.transcript.apply(ui);
        }
        self.needs_redraw = true;
    }

    fn handle_term(&mut self, ev: Event, ctl: &Controller) {
        match ev {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                self.acknowledge_program_status();
                // CG rescue first: a bare arrow/⌫ with ⌘/⌥ physically held
                // gets its modifier restored (macOS terminals drop them).
                self.handle_key(crate::input::rescue_key(key), ctl)
            }
            Event::Mouse(mouse) => {
                if matches!(
                    mouse.kind,
                    MouseEventKind::Down(_) | MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                ) {
                    self.acknowledge_program_status();
                }
                self.handle_mouse(mouse)
            }
            Event::FocusGained => {
                self.acknowledge_program_status();
            }
            Event::Resize(..) => self.needs_redraw = true,
            Event::Paste(text) => {
                self.acknowledge_program_status();
                if let Some(keys) = decode_leaked_csi_u_keys(&text) {
                    for key in keys {
                        if key.kind != KeyEventKind::Release {
                            self.handle_key(crate::input::rescue_key(key), ctl);
                        }
                    }
                    return;
                }
                // Permission has keyboard priority over a simultaneous task
                // question, so a paste cannot edit the hidden question.
                if self.permission_ask.is_some() {
                    return;
                }
                if let Some(ask) = self.user_question.as_mut() {
                    ask.sel = ask.question.options.len();
                    for ch in text.chars().filter(|ch| *ch != '\r' && *ch != '\n') {
                        if ask.custom.chars().count() >= 2000 {
                            break;
                        }
                        ask.custom.push(ch);
                    }
                    self.needs_redraw = true;
                    return;
                }
                if self.modal_open() || self.active_subagent.is_some() {
                    return;
                }
                // The composer is multi-line (soft wrap, ctrl+j), so a paste
                // keeps its line structure instead of being flattened to
                // spaces. `insert_str` understands `\n`; normalize the stray
                // CR-only endings some terminals (iTerm2 et al.) send.
                let text = text.replace("\r\n", "\n").replace('\r', "\n");
                if let Some(edit) = self.queue.edit.as_mut() {
                    edit.delete_confirm = false;
                }
                self.input.insert_str(&text);
                self.input_sel = None;
                self.reconcile_attachments();
                self.refresh_file_menu();
                self.needs_redraw = true;
            }
            _ => {}
        }
    }

    /// grok-build mouse semantics, scaled down: wheel scrolls; left-drag
    /// selects with a live highlight (auto-scrolling at the pane edges) and
    /// copies on release; double-click selects & copies a word. Shift+drag
    /// bypasses capture in most terminals → native selection still works.
    fn handle_mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                if self.todo_dialog.is_some() {
                    self.todo_dialog_scroll_by(-3);
                } else if self.view_overlay.is_some() {
                    self.view_scroll_by(-3);
                } else if self.picker.is_some() {
                    self.picker_scroll_by(-1);
                } else {
                    self.mouse_scroll(3, mouse.column, mouse.row);
                }
            }
            MouseEventKind::ScrollDown => {
                if self.todo_dialog.is_some() {
                    self.todo_dialog_scroll_by(3);
                } else if self.view_overlay.is_some() {
                    self.view_scroll_by(3);
                } else if self.picker.is_some() {
                    self.picker_scroll_by(1);
                } else {
                    self.mouse_scroll(-3, mouse.column, mouse.row);
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.needs_redraw = true;
                // The cap row's progress chip opens the todo dialog. No other
                // modal may be up: the chip sits under an open dialog.
                if self.plan_chip_at(mouse.column, mouse.row) && !self.modal_open() {
                    self.input_sel = None;
                    self.input_selecting = false;
                    self.open_todo_dialog();
                    return;
                }
                // The `↥` glyph right of the project path walks the session's
                // user prompts (newest first, then back, then wrapping).
                if self.prompt_jump_btn_hit(mouse.column, mouse.row) && !self.modal_open() {
                    self.input_sel = None;
                    self.input_selecting = false;
                    self.jump_to_user_prompt();
                    return;
                }
                // Clicking a tool block toggles its expand/collapse instead of
                // starting a text selection. A modal owns the screen: clicks
                // must not reach the chrome behind it.
                if !self.modal_open() {
                    if let Some(ci) = self.tool_at(mouse.column, mouse.row) {
                        self.sel = None;
                        self.selecting = false;
                        self.last_click = None;
                        self.input_selecting = false;
                        self.toggle_tool(ci);
                        return;
                    }
                }
                // The `↓ N` chip in the meta row is the way back down: one
                // click drops the scroll and follows the tail again.
                if self.scroll_btn_hit(mouse.column, mouse.row) && !self.modal_open() {
                    self.input_sel = None;
                    self.input_selecting = false;
                    self.scroll_up = 0;
                    self.needs_redraw = true;
                    return;
                }
                // A click inside the composer well places the caret at the
                // clicked char and arms a drag-selection; the chat highlight is
                // dismissed first, like any click outside that pane.
                if !self.modal_open() && self.input_hit(mouse.column, mouse.row) {
                    self.sel = None;
                    self.selecting = false;
                    self.last_click = None;
                    let cell = self.input_cell_at(mouse.column, mouse.row);
                    let offset =
                        self.input
                            .screen_to_char(self.composer_wrap_width, cell.0, cell.1);
                    self.input.set_cursor_char(offset);
                    self.input_sel = Some(InputSel {
                        anchor: cell,
                        head: cell,
                    });
                    self.input_selecting = true;
                    self.refresh_file_menu();
                    return;
                }
                if self.modal_open() {
                    return;
                }
                let Some(p) = self.chat_hit(mouse.column, mouse.row) else {
                    // Click outside the chat pane dismisses the highlight.
                    self.sel = None;
                    self.selecting = false;
                    self.input_sel = None;
                    self.input_selecting = false;
                    return;
                };
                self.input_sel = None;
                self.input_selecting = false;
                let double = self.last_click.take().is_some_and(|(at, x, y)| {
                    at.elapsed() < DOUBLE_CLICK_WINDOW
                        && x.abs_diff(mouse.column) <= 1
                        && y == mouse.row
                });
                self.last_click = Some((Instant::now(), mouse.column, mouse.row));
                if double {
                    self.select_word_at(p);
                } else {
                    self.sel = Some(Selection { anchor: p, head: p });
                    self.selecting = true;
                }
            }
            MouseEventKind::Drag(MouseButton::Left) if self.selecting => {
                // Edge auto-scroll (grok: compute_autoscroll): dragging
                // past the pane keeps scrolling while events arrive.
                let a = self.chat_view.area;
                if mouse.row < a.y {
                    self.scroll_by(2);
                } else if mouse.row >= a.y.saturating_add(a.height) {
                    self.scroll_by(-2);
                }
                let head = self.chat_clamp(mouse.column, mouse.row);
                if let Some(sel) = &mut self.sel {
                    sel.head = head;
                }
                self.needs_redraw = true;
            }
            MouseEventKind::Up(MouseButton::Left) if self.selecting => {
                self.selecting = false;
                self.finish_selection();
            }
            MouseEventKind::Drag(MouseButton::Left) if self.input_selecting => {
                // The head snaps to the well's edges: a drag above the well
                // selects to its top visible row, below it to the bottom row.
                let head = self.input_cell_at(mouse.column, mouse.row);
                if let Some(sel) = &mut self.input_sel {
                    sel.head = head;
                }
                self.needs_redraw = true;
            }
            MouseEventKind::Up(MouseButton::Left) if self.input_selecting => {
                self.input_selecting = false;
                self.finish_input_selection();
            }
            MouseEventKind::Moved => {
                // grok-style hover: track which inline chip the pointer is
                // over; redraw only on changes (mouse moves are a firehose).
                let hover = self.chip_at(mouse.column, mouse.row);
                if hover != self.hover_att {
                    self.hover_att = hover;
                    self.needs_redraw = true;
                }
                // The todo progress chip is a button: brighten it under the
                // pointer so the dialog is discoverable without a tooltip.
                let chip_hover = self.plan_chip_at(mouse.column, mouse.row) && !self.modal_open();
                if chip_hover != self.hover_plan_chip {
                    self.hover_plan_chip = chip_hover;
                    self.needs_redraw = true;
                }
                // Same affordance for the `↥` prompt-jump glyph.
                let jump_hover =
                    self.prompt_jump_btn_hit(mouse.column, mouse.row) && !self.modal_open();
                if jump_hover != self.hover_prompt_jump_btn {
                    self.hover_prompt_jump_btn = jump_hover;
                    self.needs_redraw = true;
                }
                // …and for the meta row's `↓ N` scroll chip.
                let scroll_hover =
                    self.scroll_btn_hit(mouse.column, mouse.row) && !self.modal_open();
                if scroll_hover != self.hover_scroll_btn {
                    self.hover_scroll_btn = scroll_hover;
                    self.needs_redraw = true;
                }
            }
            _ => {}
        }
    }

    /// Char-index spans of live `[image n]` tokens in the draft, sorted by
    /// position: `(start, end_exclusive, attachment idx)`.
    pub fn token_spans(&self) -> Vec<(usize, usize, usize)> {
        let buf = &self.input.buf();
        let mut spans = Vec::new();
        for (idx, att) in self.pending_images.iter().enumerate() {
            if let Some(byte) = buf.find(&att.token) {
                let start = buf[..byte].chars().count();
                spans.push((start, start + att.token.chars().count(), idx));
            }
        }
        spans.sort_unstable();
        spans
    }

    /// Cut the whole token when `cursor` deletes into one (backward: the
    /// char left of the cursor; forward: the char at it). Returns whether
    /// a token was cut.
    fn delete_token_at(&mut self, cursor: usize, backward: bool) -> bool {
        let probe = if backward {
            let Some(p) = cursor.checked_sub(1) else {
                return false;
            };
            p
        } else {
            cursor
        };
        let Some(&(start, end, idx)) = self
            .token_spans()
            .iter()
            .find(|(s, e, _)| probe >= *s && probe < *e)
        else {
            return false;
        };
        self.input.delete_char_range(start, end);
        if let Some(att) = self.pending_images.remove(idx) {
            self.show_tip(
                self.locale
                    .tr("removed {n}", "已移除 {n}")
                    .replace("{n}", &att.name),
            );
        }
        true
    }

    /// Drop attachments whose token no longer survives in the draft text.
    fn reconcile_attachments(&mut self) {
        if self.pending_images.reconcile(&self.input.buf()) > 0 {
            self.hover_att = None;
            self.needs_redraw = true;
        }
        // A pinned preview dies with its image (sent, deleted, draft
        // cleared); a stale id is inert either way, so this is hygiene.
        if self
            .preview_pin
            .is_some_and(|id| !self.pending_images.iter().any(|att| att.id == id))
        {
            self.preview_pin = None;
        }
    }

    /// The chip to preview: mouse hover wins, else the chip the text
    /// cursor sits in or immediately after (“光标在附近”), else the image
    /// staged a moment ago — whose preview stays up while its caption is
    /// being typed (see `preview_pin`).
    pub fn preview_att(&self) -> Option<usize> {
        if let Some(idx) = self.hover_att {
            return Some(idx);
        }
        let c = self.input.cursor_char();
        if let Some(&(_, _, idx)) = self
            .token_spans()
            .iter()
            .find(|(s, e, _)| c >= *s && c <= *e)
        {
            return Some(idx);
        }
        let id = self.preview_pin?;
        self.pending_images.iter().position(|att| att.id == id)
    }

    /// Hit-test a screen cell against the inline chips drawn this frame.
    fn chip_at(&self, col: u16, row: u16) -> Option<usize> {
        self.att_chips
            .iter()
            .find(|(r, _)| {
                col >= r.x
                    && col < r.x.saturating_add(r.width)
                    && row >= r.y
                    && row < r.y.saturating_add(r.height)
            })
            .map(|(_, idx)| *idx)
    }

    /// Hit-test a screen cell against the cap row's todo progress chip drawn
    /// this frame.
    fn plan_chip_at(&self, col: u16, row: u16) -> bool {
        self.plan_chip.is_some_and(|r| {
            col >= r.x
                && col < r.x.saturating_add(r.width)
                && row >= r.y
                && row < r.y.saturating_add(r.height)
        })
    }

    /// A modal owns the screen: clicks must not reach the chrome behind it,
    /// and the keys it takes never reach the composer either (every card is
    /// checked ahead of the draft in `handle_key_inner`), so `ui::draw_input`
    /// asks this before painting the composer caret.
    pub(crate) fn modal_open(&self) -> bool {
        self.confirm.is_some()
            || self.todo_dialog.is_some()
            || self.view_overlay.is_some()
            || self.permission_ask.is_some()
            || self.user_question.is_some()
            || self.picker.is_some()
    }

    /// Hit-test a screen cell against the cap row's `↥` prompt-jump glyph
    /// drawn this frame.
    fn prompt_jump_btn_hit(&self, col: u16, row: u16) -> bool {
        self.prompt_jump_btn.is_some_and(|r| {
            col >= r.x
                && col < r.x.saturating_add(r.width)
                && row >= r.y
                && row < r.y.saturating_add(r.height)
        })
    }

    /// Hit-test a screen cell against the meta row's `↓ N` scroll chip drawn
    /// this frame (absent while the tail is already on screen).
    fn scroll_btn_hit(&self, col: u16, row: u16) -> bool {
        self.scroll_btn.is_some_and(|r| {
            col >= r.x
                && col < r.x.saturating_add(r.width)
                && row >= r.y
                && row < r.y.saturating_add(r.height)
        })
    }

    /// `↥` click: jump the chat view to a user prompt. The first click goes to
    /// the newest prompt, each further click walks one prompt back, and the
    /// oldest wraps to the newest again. The target is anchored to the top of
    /// the chat pane and flashed for [`PROMPT_FLASH_TTL`]; the last target is
    /// remembered in memory only, so jumping resumes where it stopped.
    fn jump_to_user_prompt(&mut self) {
        let area = self.chat_view.area;
        if area.width == 0 || area.height == 0 {
            return;
        }
        // Same inputs as `ui::draw_chat`: the line indices must match the
        // frame the anchor lands on (thumbnail rows included).
        let layout = self.displayed_transcript().layout(
            &self.theme,
            area.width,
            self.spinner(),
            crate::pet::kitty_supported(),
        );
        if layout.users.is_empty() {
            self.show_tip(self.locale.tr(
                "no user prompts yet — ↥ finds them once you send one",
                "还没有用户输入 —— 发送后 ↥ 即可跳转",
            ));
            return;
        }
        // The running indicator rides as one extra tail line in `draw_chat`;
        // include it so the anchored viewport matches the next frame.
        let total = layout.lines.len() + usize::from(crate::ui::state_line_shown(self));
        let h = area.height as usize;
        let max_scroll = total.saturating_sub(h);
        let target = match self
            .prompt_jump_cell
            .and_then(|cell| layout.users.iter().position(|p| p.cell == cell))
        {
            // A previous jump: continue walking backward from it…
            Some(rank) if rank > 0 => layout.users[rank - 1],
            // …and the oldest prompt wraps back to the newest.
            Some(_) => layout.users[layout.users.len() - 1],
            // No previous jump (fresh session, view switch, or the target cell
            // is gone): start at the newest prompt.
            None => layout.users[layout.users.len() - 1],
        };
        let from_newest = layout
            .users
            .iter()
            .rposition(|p| p.cell == target.cell)
            .map(|rank| layout.users.len() - rank)
            .unwrap_or(1);
        self.prompt_jump_cell = Some(target.cell);
        // Anchor the prompt's first line to the top of the chat pane and flash
        // its rows for a few seconds.
        let start = target.line.min(max_scroll);
        let end = start.saturating_add(h).min(total);
        self.scroll_up = total.saturating_sub(end);
        self.prompt_flash = Some((target.cell, Instant::now() + PROMPT_FLASH_TTL));
        self.needs_redraw = true;
        self.show_tip(format!(
            "↥ {} {from_newest}/{} · {}",
            self.locale.tr("user prompt", "用户输入"),
            layout.users.len(),
            self.locale.tr("newest first", "从最新往前"),
        ));
    }

    /// Open the todo progress dialog for the live checklist (the cap row's
    /// progress chip). A cleared plan has nothing to show and never opens.
    fn open_todo_dialog(&mut self) {
        if self.plan.is_none() {
            return;
        }
        self.todo_dialog = Some(TodoDialog { scroll: 0 });
        self.needs_redraw = true;
    }

    /// Scroll the open todo dialog (wheel and keyboard share this path); the
    /// renderer clamps to the content height, so a large value reaches the end.
    fn todo_dialog_scroll_by(&mut self, delta: i64) {
        if let Some(dialog) = self.todo_dialog.as_mut() {
            if delta < 0 {
                dialog.scroll = dialog.scroll.saturating_sub(delta.unsigned_abs() as usize);
            } else {
                dialog.scroll = dialog.scroll.saturating_add(delta as usize);
            }
            self.needs_redraw = true;
        }
    }

    /// Hit-test a screen cell against the chat pane; `None` outside it.
    fn chat_hit(&self, col: u16, row: u16) -> Option<SelPoint> {
        let a = self.chat_view.area;
        if self.chat_view.lines.is_empty()
            || col < a.x
            || col >= a.x.saturating_add(a.width)
            || row < a.y
            || row >= a.y.saturating_add(a.height)
        {
            return None;
        }
        // The snapshot covers only the viewport: clamp the screen row to it
        // (content shorter than the pane) — absolute line = top + rel.
        let rel = ((row - a.y) as usize).min(self.chat_view.lines.len() - 1);
        Some(SelPoint {
            line: self.chat_view.top + rel,
            col: (col - a.x) as usize,
        })
    }

    /// Like `chat_hit`, but clamps to the pane so drags outside it still
    /// extend the selection to the nearest edge.
    fn chat_clamp(&self, col: u16, row: u16) -> SelPoint {
        let a = self.chat_view.area;
        let col = col.clamp(a.x, a.x.saturating_add(a.width.saturating_sub(1)));
        let row = row.clamp(a.y, a.y.saturating_add(a.height.saturating_sub(1)));
        self.chat_hit(col, row)
            .unwrap_or(SelPoint { line: 0, col: 0 })
    }

    /// The transcript cell that owns the line under a screen cell, if any.
    fn tool_at(&self, col: u16, row: u16) -> Option<usize> {
        let p = self.chat_hit(col, row)?;
        self.chat_view.line_owner(p.line)
    }

    /// Mouse wheel always scrolls the conversation, including over tool cards.
    fn mouse_scroll(&mut self, delta: i64, _col: u16, _row: u16) {
        self.scroll_by(delta);
    }

    /// Scroll the open plugin view overlay (wheel and keyboard share this
    /// path). The renderer clamps to the actual content height, so a large
    /// value (End) reliably reaches the bottom.
    fn view_scroll_by(&mut self, delta: i64) {
        if let Some(view) = self.view_overlay.as_mut() {
            if delta < 0 {
                view.scroll = view.scroll.saturating_sub(delta.unsigned_abs() as usize);
            } else {
                view.scroll = view.scroll.saturating_add(delta as usize);
            }
            self.needs_redraw = true;
        }
    }

    /// Toggle a tool between its collapsed viewport and full expansion.
    fn toggle_tool(&mut self, ci: usize) {
        let expanded = {
            let Some(cell) = self.displayed_transcript_mut().cells.get_mut(ci) else {
                return;
            };
            cell.expanded = !cell.expanded;
            cell.expanded
        };
        let label = self.locale.tr(
            if expanded { "expanded" } else { "collapsed" },
            if expanded { "已展开" } else { "已折叠" },
        );
        self.show_tip(format!(
            "{label} {}",
            self.locale
                .tr("tool output · click toggles", "工具输出 · 点击切换")
        ));
        self.needs_redraw = true;
    }

    /// grok `finish_text_drag`: reconstruct the dragged text and copy it —
    /// the highlight persists only when something actually reached the
    /// clipboard path. A plain click (caret) just clears the highlight.
    fn finish_selection(&mut self) {
        self.needs_redraw = true;
        let Some(sel) = self.sel else { return };
        if sel.is_caret() {
            self.sel = None;
            return;
        }
        let text = self.selection_text(sel);
        if text.trim().is_empty() {
            self.sel = None;
            return;
        }
        self.copy_text(&text);
    }

    fn copy_text(&mut self, text: &str) {
        let chars = text.chars().count();
        if crate::clipboard::copy(text) {
            self.show_tip(
                self.locale
                    .tr(
                        "✓ copied {n} chars — esc clears the highlight",
                        "✓ 已复制 {n} 个字符 —— esc 清除高亮",
                    )
                    .replace("{n}", &chars.to_string()),
            );
        } else {
            self.show_tip(self.locale.tr(
                "copy failed — hold shift and drag for the terminal's native selection",
                "复制失败 —— 按住 shift 拖动可用终端自带的选择",
            ));
        }
    }

    /// The composer well's text width — the same wrap width the widget was
    /// laid out with this frame (`ui::draw_input`).
    fn input_avail(&self) -> usize {
        self.composer_wrap_width.max(1)
    }

    /// Is this screen cell inside the composer well?
    fn input_hit(&self, col: u16, row: u16) -> bool {
        let a = self.composer_area;
        a.width > 0
            && a.height > 0
            && col >= a.x
            && col < a.right()
            && row >= a.y
            && row < a.bottom()
    }

    /// Map a screen cell to a well-local `(row, col)` in the same coordinates
    /// as [`ComposerEditor::screen_to_char`] (the well's viewport scroll
    /// applied), clamped into the visible text area.
    fn input_cell_at(&self, col: u16, row: u16) -> (usize, usize) {
        let a = self.composer_area;
        let rel_row = (row.saturating_sub(a.y) as usize)
            .min(a.height.saturating_sub(1) as usize)
            .saturating_add(self.input_top);
        let rel_col = (col.saturating_sub(a.x) as usize).min(self.input_avail().saturating_sub(1));
        (rel_row, rel_col)
    }

    /// Ordered char boundaries covered by the composer drag-selection — both
    /// endpoint cells inclusive, so either drag direction covers exactly the
    /// cells the pointer crossed. `None` without a selection.
    pub(crate) fn input_selection_range(&mut self) -> Option<(usize, usize)> {
        let sel = self.input_sel?;
        let (s, e) = if sel.anchor <= sel.head {
            (sel.anchor, sel.head)
        } else {
            (sel.head, sel.anchor)
        };
        let avail = self.input_avail();
        let start = self.input.screen_to_char(avail, s.0, s.1);
        let end = self.input.screen_to_char_end(avail, e.0, e.1);
        (start < end).then_some((start, end))
    }

    /// Copy the dragged composer selection; the highlight persists until the
    /// next click or Esc, mirroring the chat pane. A plain click (a caret)
    /// just clears the highlight.
    fn finish_input_selection(&mut self) {
        self.needs_redraw = true;
        let Some(sel) = self.input_sel else { return };
        if sel.anchor == sel.head {
            self.input_sel = None;
            return;
        }
        let Some((a, b)) = self.input_selection_range() else {
            self.input_sel = None;
            return;
        };
        let text = self.input.chars_between(a, b);
        if text.trim().is_empty() {
            self.input_sel = None;
            return;
        }
        self.copy_text(&text);
    }

    /// Extract the selected text from the layout snapshot: cell-range slices
    /// per line, trailing whitespace trimmed, joined with newlines.
    pub fn selection_text(&self, sel: Selection) -> String {
        let lines = &self.chat_view.lines;
        if lines.is_empty() {
            return String::new();
        }
        let top = self.chat_view.top;
        let (s, e) = sel.ordered();
        if e.line < top {
            return String::new(); // selection entirely above the viewport
        }
        let first = s.line.saturating_sub(top);
        let last = (e.line - top).min(lines.len() - 1);
        if first > last {
            return String::new(); // starts below the captured viewport
        }
        let mut out = Vec::with_capacity(last - first + 1);
        for (li, text) in lines.iter().enumerate().take(last + 1).skip(first) {
            let c0 = if li + top == s.line { s.col } else { 0 };
            let c1 = if li + top == e.line {
                e.col + 1
            } else {
                usize::MAX
            };
            out.push(slice_by_cells(text, c0, c1).trim_end().to_string());
        }
        out.join("\n")
    }

    /// Double-click: select the whitespace-delimited word under the pointer
    /// and copy it right away (grok's word select & copy).
    fn select_word_at(&mut self, p: SelPoint) {
        let Some(line) = self.chat_view.line_text(p.line) else {
            return;
        };
        let Some((col, width, word)) = word_span(line, p.col) else {
            self.sel = None;
            return;
        };
        self.sel = Some(Selection {
            anchor: SelPoint { line: p.line, col },
            head: SelPoint {
                line: p.line,
                col: col + width - 1,
            },
        });
        self.selecting = false;
        let word = word.clone();
        self.copy_text(&word);
    }

    /// Where the per-workspace mode cache lives (beside the session logs).
    fn modes_cache_path(cfg: &RuntimeConfig) -> std::path::PathBuf {
        std::path::Path::new(&cfg.home).join("abylab-modes.json")
    }

    /// Last-known mode facts for this workspace; `plan` never carries over
    /// (it is a per-session switch).
    fn load_modes_cache(cfg: &RuntimeConfig) -> Option<Modes> {
        let text = std::fs::read_to_string(Self::modes_cache_path(cfg)).ok()?;
        let root: serde_json::Value = serde_json::from_str(&text).ok()?;
        let entry = root.get("workspaces")?.get(&cfg.workspace)?;
        let mut modes: Modes = serde_json::from_value(entry.clone()).ok()?;
        modes.plan = false;
        Some(modes)
    }

    /// Merge this workspace's mode facts into the cache file; failures are
    /// silent (the cache is a convenience, never a requirement).
    fn save_modes_cache(&self) {
        let path = Self::modes_cache_path(&self.cfg);
        let mut root: serde_json::Value = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        if !root.is_object() {
            root = serde_json::json!({});
        }
        // Repair a hand-edited or truncated cache: indexing a non-object
        // `workspaces` would panic instead of replacing it.
        if !root["workspaces"].is_object() {
            root["workspaces"] = serde_json::json!({});
        }
        let Ok(entry) = serde_json::to_value(&self.modes) else {
            return;
        };
        root["workspaces"][&self.cfg.workspace] = entry;
        atomic_write_text(&path, &root.to_string());
    }

    fn locale_settings_path(cfg: &RuntimeConfig) -> std::path::PathBuf {
        settings_path(&cfg.home)
    }

    fn load_settings(cfg: &RuntimeConfig) -> UiSettings {
        UiSettings::load(&cfg.home)
    }

    /// Persist the durable UI preferences (language, model, effort,
    /// permission, appearance) into `$ABYLAB_HOME/settings.json`. Failures
    /// are silent: settings are a convenience, never a requirement.
    fn save_settings(&self) {
        let path = Self::locale_settings_path(&self.cfg);
        let Ok((web, messages)) = UiSettings::load_network(&self.cfg.home) else {
            return;
        };
        let settings = UiSettings {
            messages,
            // CLI overrides are one-run choices; preserve the saved web section.
            web,
            language: self.locale,
            model: Some(self.cfg.model.clone()),
            effort: self.modes.effort.clone(),
            permission: self.modes.permission.clone(),
            theme: Some(self.theme.mode.as_str().to_string()),
            palette: Some(self.active_palette_id.clone()),
            enter: Some(self.enter.as_str().to_string()),
        };
        let Ok(text) = serde_json::to_string_pretty(&settings) else {
            return;
        };
        atomic_write_text(&path, &text);
    }

    /// `/login <apikey>` — persist the key in the managed credential store
    /// and hand it to the running driver. Mirrors DeepSeek Harness: keys are
    /// write-only, so confirmations carry a redacted descriptor, never the
    /// literal value.
    fn login(&mut self, arg: &str, ctl: &Controller) {
        let key = arg.trim();
        if key.is_empty() {
            let status = match self.cfg.credential_source() {
                Some(source) => format!("api key present · {source}"),
                None => self
                    .locale
                    .tr(
                        "no key stored — usage: /login <apikey>",
                        "未存储 key — 用法：/login <apikey>",
                    )
                    .to_string(),
            };
            self.transcript.push_notice(NoticeLevel::Info, status);
            self.needs_redraw = true;
            return;
        }
        match crate::credentials::store_key(&self.cfg.home, crate::credentials::API_KEY_REF, key) {
            Ok(()) => {
                self.cfg.api_key = Some(key.to_string());
                self.cfg.key_origin = Some(crate::runtime::KeyOrigin::Stored);
                ctl.send(Cmd::SetApiKey {
                    key: Some(key.to_string()),
                });
                self.transcript.push_notice(
                    NoticeLevel::Info,
                    format!(
                        "{} · {} · {}",
                        self.locale.tr("api key stored", "api key 已保存"),
                        crate::credentials::redact(key),
                        crate::credentials::CREDENTIALS_FILENAME,
                    ),
                );
            }
            Err(err) => {
                self.transcript.push_notice(
                    NoticeLevel::Error,
                    format!("{} · {err}", self.locale.tr("login failed", "login 失败")),
                );
            }
        }
        self.needs_redraw = true;
    }

    /// `/logout` — remove the stored credential from the managed store. A
    /// `--api-key` launch override is read-only by design (this run's
    /// explicit intent cannot be edited from inside), so it keeps running
    /// and a notice says so; a stored key that is live is dropped by the
    /// driver at the next `/new` or restart (abycore cannot run keyless).
    fn logout(&mut self, ctl: &Controller) {
        let deleted =
            match crate::credentials::delete_key(&self.cfg.home, crate::credentials::API_KEY_REF) {
                Ok(deleted) => deleted,
                Err(err) => {
                    self.transcript.push_notice(
                        NoticeLevel::Error,
                        format!("{} · {err}", self.locale.tr("logout failed", "logout 失败")),
                    );
                    self.needs_redraw = true;
                    return;
                }
            };
        let live_stored = matches!(self.cfg.key_origin, Some(crate::runtime::KeyOrigin::Stored));
        if live_stored {
            self.cfg.api_key = None;
            self.cfg.key_origin = None;
            ctl.send(Cmd::SetApiKey { key: None });
        }
        let text = if deleted {
            self.locale
                .tr("stored api key removed", "已删除保存的 api key")
        } else if live_stored {
            self.locale.tr(
                "no stored key — the live key was cleared",
                "没有已保存的 key — 已清除运行中的 key",
            )
        } else {
            self.locale.tr("no stored key", "没有已保存的 key")
        };
        let note = match self.cfg.key_origin {
            Some(crate::runtime::KeyOrigin::Flag) => {
                " · --api-key flag key keeps running".to_string()
            }
            _ => String::new(),
        };
        self.transcript
            .push_notice(NoticeLevel::Info, format!("{text}{note}"));
        self.needs_redraw = true;
    }

    fn set_locale(&mut self, arg: &str) {
        let next = if arg.trim().is_empty() {
            self.locale.alternate()
        } else if let Some(locale) = Locale::parse(arg) {
            locale
        } else {
            self.show_tip(
                self.locale
                    .tr("usage: /lang [zh|en]", "用法：/lang [zh|en]"),
            );
            return;
        };
        self.locale = next;
        self.transcript.set_locale(next);
        for view in &mut self.subagents {
            view.transcript.set_locale(next);
        }
        self.save_settings();
        self.show_tip(match next {
            Locale::En => "Language switched to English",
            Locale::Zh => "界面语言已切换为中文",
        });
        self.needs_redraw = true;
    }

    pub fn scroll_by(&mut self, delta: i64) {
        // JumpTop stores `usize::MAX` until the next draw clamps it. Resolve
        // that sentinel against the last layout first: casting it to i64
        // yields -1, and a scroll batched after Home would teleport to the
        // wrong end of the viewport.
        let cur = if self.scroll_up == usize::MAX {
            self.chat_view
                .total
                .saturating_sub(self.chat_view.area.height as usize) as i64
        } else {
            self.scroll_up as i64
        };
        self.scroll_up = (cur + delta).max(0) as usize; // clamped to content in ui::draw
        self.needs_redraw = true;
    }

    /// The todo dialog is a read-only review pane: arrows/wheel scroll it and
    /// esc/enter close it, exactly like the view overlay.
    fn handle_todo_dialog_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Up => self.todo_dialog_scroll_by(-1),
            KeyCode::Down => self.todo_dialog_scroll_by(1),
            KeyCode::PageUp => self.todo_dialog_scroll_by(-5),
            KeyCode::PageDown => self.todo_dialog_scroll_by(5),
            KeyCode::Home => {
                if let Some(dialog) = self.todo_dialog.as_mut() {
                    dialog.scroll = 0;
                    self.needs_redraw = true;
                }
            }
            KeyCode::End => {
                // Render clamps to the content height, so `usize::MAX` is
                // reliably the bottom of the checklist.
                if let Some(dialog) = self.todo_dialog.as_mut() {
                    dialog.scroll = usize::MAX;
                    self.needs_redraw = true;
                }
            }
            KeyCode::Esc | KeyCode::Enter if key.modifiers == KeyModifiers::NONE => {
                self.todo_dialog = None;
                self.needs_redraw = true;
            }
            _ => {}
        }
    }

    fn handle_view_key(&mut self, key: KeyEvent) {
        // Scroll keys work regardless of modifier bits: terminals that
        // report arrows with modifiers (kitty keyboard protocol and friends)
        // must still scroll the view. The view has no other arrow bindings.
        match key.code {
            KeyCode::Up => {
                self.view_scroll_by(-1);
                return;
            }
            KeyCode::Down => {
                self.view_scroll_by(1);
                return;
            }
            KeyCode::PageUp => {
                self.view_scroll_by(-5);
                return;
            }
            KeyCode::PageDown => {
                self.view_scroll_by(5);
                return;
            }
            KeyCode::Home => {
                if let Some(view) = self.view_overlay.as_mut() {
                    view.scroll = 0;
                    self.needs_redraw = true;
                }
                return;
            }
            KeyCode::End => {
                // Render clamps to the content height, so `usize::MAX` is
                // reliably the bottom of the view.
                if let Some(view) = self.view_overlay.as_mut() {
                    view.scroll = usize::MAX;
                    self.needs_redraw = true;
                }
                return;
            }
            _ => {}
        }
        if key.modifiers != KeyModifiers::NONE {
            return;
        }
        // Esc/Enter close the view: `/keys` and other builtin chrome own the
        // modal entirely; no host notification leaves the painter.
        if matches!(key.code, KeyCode::Esc | KeyCode::Enter) {
            self.view_overlay = None;
        }
    }

    fn handle_key(&mut self, key: KeyEvent, ctl: &Controller) {
        self.acknowledge_program_status();
        self.handle_key_inner(key, ctl);
        // Every handled key ends here: Esc, a closed list or a moved
        // highlight drops a stale theme preview (see `handle` for the
        // non-key events).
        self.reconcile_theme_preview();
    }

    fn handle_key_inner(&mut self, key: KeyEvent, ctl: &Controller) {
        self.needs_redraw = true;
        // DSH_TUI_KEYDEBUG=1: surface exactly what the terminal delivered
        // (after CG rescue) in the tip row — kills keybinding mysteries.
        if self.key_debug {
            self.show_tip(format!("key: {:?} + {:?}", key.modifiers, key.code));
        }

        // ACP tool permission sits above session pickers (Backchat ask panel).
        if self.permission_ask.is_some() {
            self.handle_permission_ask_key(key);
            return;
        }
        if self.user_question.is_some() {
            self.handle_user_question_key(key);
            return;
        }

        // A local destructive-action card (`/delete`) owns input next: the
        // host asks above win because they block a running tool.
        if self.confirm.is_some() {
            self.handle_confirm_key(key, ctl);
            return;
        }

        if self.todo_dialog.is_some() {
            self.handle_todo_dialog_key(key);
            return;
        }

        if self.view_overlay.is_some() {
            self.handle_view_key(key);
            return;
        }

        // --- model picker overlay steals input first (grok modal semantics)
        if self.picker.is_some() {
            self.handle_picker_key(key, ctl);
            return;
        }

        if self.active_subagent.is_some() {
            if key.code == KeyCode::Char('q') && key.modifiers == KeyModifiers::NONE {
                self.handle_esc(ctl);
                return;
            }
            if key.code == KeyCode::Down && key.modifiers == KeyModifiers::NONE {
                self.open_subagent_switcher();
                return;
            }
            let ctx = crate::input::KeyCtx {
                input_empty: true,
                history_active: false,
            };
            if let Some(action) = crate::input::classify(&key, ctx) {
                match action {
                    Action::Esc
                    | Action::Quit
                    | Action::ToggleTheme
                    | Action::ScrollHalfUp
                    | Action::ScrollHalfDown
                    | Action::PageUp
                    | Action::PageDown
                    | Action::JumpTop
                    | Action::JumpTail => self.dispatch(action, ctl),
                    _ => {}
                }
            }
            return;
        }

        if key.code == KeyCode::Down
            && key.modifiers == KeyModifiers::NONE
            && self.active_subagent.is_none()
            && self.input.is_empty()
            && self.input.hist_pos.is_none()
            && !self.subagents.is_empty()
        {
            self.open_subagent_switcher();
            return;
        }

        // Vim mode: plain keys become vim commands, but only with no
        // modal above (overlays and forms keep their own key handling; a
        // vim Insert-mode Esc cancels the ask/picker instead of toggling
        // vim, and normal-mode letters never land in a hidden composer).
        if self.vim.is_active() && self.vim.handle_key(&key, &mut self.input) {
            self.reconcile_attachments();
            self.refresh_file_menu();
            return;
        }

        // The @file browser owns its navigation keys while open; everything
        // else falls through to normal editing (which re-syncs the browser
        // through `refresh_file_menu`). Enter settles, Tab drills into a
        // directory, → follows the explorer's enter semantics.
        if let Some(menu) = &mut self.file_menu {
            use crate::file_ref::{navigate, ExplorerInput as XIn};
            // ctrl+h toggles hidden files/dirs (the explorer's own binding
            // for ToggleShowHidden); it stays modal while the browser is
            // open, like the navigation keys.
            if key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('h') {
                navigate(menu, XIn::ToggleShowHidden);
                return;
            }
            if key.modifiers == KeyModifiers::NONE {
                match key.code {
                    KeyCode::Up => {
                        navigate(menu, XIn::Up);
                        return;
                    }
                    KeyCode::Down => {
                        navigate(menu, XIn::Down);
                        return;
                    }
                    KeyCode::Home => {
                        navigate(menu, XIn::Home);
                        return;
                    }
                    KeyCode::End => {
                        navigate(menu, XIn::End);
                        return;
                    }
                    KeyCode::PageUp => {
                        navigate(menu, XIn::PageUp);
                        return;
                    }
                    KeyCode::PageDown => {
                        navigate(menu, XIn::PageDown);
                        return;
                    }
                    KeyCode::Left => {
                        navigate(menu, XIn::Left);
                        return;
                    }
                    KeyCode::Right | KeyCode::Tab => {
                        self.file_menu_drill();
                        return;
                    }
                    KeyCode::Enter => {
                        self.file_menu_settle();
                        return;
                    }
                    KeyCode::Esc => {
                        self.dismiss_file_menu();
                        return;
                    }
                    _ => {}
                }
            }
        }

        // The slash menu owns vertical arrows while it is visible. Ordinary
        // non-empty drafts use them for visual-line cursor motion below.
        if key.modifiers == KeyModifiers::NONE && self.input.buf().starts_with('/') {
            let n = self.slash_matches().len();
            if n > 0 {
                match key.code {
                    KeyCode::Up => self.slash_sel = self.slash_sel.checked_sub(1).unwrap_or(n - 1),
                    KeyCode::Down => self.slash_sel = (self.slash_sel + 1) % n,
                    _ => {}
                }
                if matches!(key.code, KeyCode::Up | KeyCode::Down) {
                    // A `/theme ` candidate row previews the palette the
                    // highlight just landed on (mirrors the theme dialog);
                    // the dark/light rows name no pack and revert instead.
                    self.preview_slash_theme();
                    return;
                }
            }
        }

        // The queue editor owns ctrl+d while an item is loaded (the keymap
        // would read it as delete-forward): first press arms, second deletes.
        if self.queue.edit.is_some()
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && key.code == KeyCode::Char('d')
        {
            self.delete_queue_edit(ctl);
            return;
        }
        if let Some(edit) = self.queue.edit.as_mut() {
            edit.delete_confirm = false;
        }

        let ctx = crate::input::KeyCtx {
            input_empty: self.input.is_empty(),
            // While a history entry is on screen, ↑/↓ keep browsing it instead
            // of moving inside the recalled draft; any edit clears `hist_pos`
            // in the editor and hands the arrows back to cursor motion.
            history_active: self.input.hist_pos.is_some(),
        };
        if let Some(action) = crate::input::classify(&key, ctx) {
            self.dispatch(action, ctl);
        }
        // Any edit may have cut an [image n] token — the tray follows the
        // text (grok's lexicon-scan model).
        self.reconcile_attachments();
        // Any edit may open/close/re-anchor the @file browser.
        self.refresh_file_menu();
    }

    /// Re-sync the @file browser with the draft: open on a fresh `@` token,
    /// re-anchor on edits, close when the token is gone.
    fn refresh_file_menu(&mut self) {
        // Vim normal mode is command editing — no mention browser.
        if self.vim.is_active() && self.vim.mode == crate::input::VimMode::Normal {
            self.file_menu = None;
            return;
        }
        // The slash menu and the @ menu are mutually exclusive.
        if self.slash_completion_open() {
            self.file_menu = None;
            return;
        }
        let (row, col) = self.input.char_to_rowcol(self.input.cursor_char());
        let Some(line) = self.input.lines().get(row).cloned() else {
            self.file_menu = None;
            self.file_menu_dismissed = None;
            return;
        };
        let Some(token) = crate::file_ref::active_at_token(&line, col) else {
            // The token is gone (draft cleared, caret left it): a fresh
            // `@` must be able to reopen the browser, so drop the
            // dismissal tag along with the menu.
            self.file_menu = None;
            self.file_menu_dismissed = None;
            return;
        };
        let tag = crate::file_ref::token_tag(token.quoted, &token.query);
        if let Some(menu) = &mut self.file_menu {
            if menu.row() != row || menu.start() != token.start || menu.end() != token.end {
                menu.retoken(row, &token);
            }
            menu.apply_query(&token.query);
        } else {
            // Esc-dismissed tokens stay closed until their text changes.
            if self.file_menu_dismissed.as_deref() == Some(tag.as_str()) {
                return;
            }
            self.file_menu_dismissed = None;
            if let Some(mut menu) = crate::file_ref::FileMenu::open(
                std::path::Path::new(&self.cfg.workspace),
                row,
                &token,
            ) {
                // The token may already carry a query (dismissed-token
                // reopen): drive the browser to it before showing.
                menu.apply_query(&token.query);
                self.file_menu = Some(menu);
            }
        }
    }

    /// `Enter` on the selected entry: replace the token with `@path` (or
    /// `@dir/` for directories) and close the browser.
    fn file_menu_settle(&mut self) {
        let Some(mention) = self
            .file_menu
            .as_ref()
            .and_then(|menu| menu.current_mention())
        else {
            return;
        };
        let (row, start, end) = {
            let menu = self.file_menu.as_ref().expect("checked above");
            (menu.row(), menu.start(), menu.end())
        };
        crate::file_ref::replace_span(&mut self.input, row, start, end, &mention);
        self.file_menu = None;
        self.reconcile_attachments();
    }

    /// `Tab` on a directory: rewrite the token to `@dir/` (quoted form
    /// keeps the quote open) and keep the browser inside the directory.
    /// `Tab` on a file settles like `Enter`.
    fn file_menu_drill(&mut self) {
        let (mention, row, start, end) = {
            let Some(menu) = self.file_menu.as_ref() else {
                return;
            };
            if menu.explorer().files().is_empty() {
                return;
            }
            let file = menu.explorer().current().clone();
            if !file.is_dir {
                self.file_menu_settle();
                return;
            }
            let rel = crate::file_ref::relative_path(menu.base(), &file.path);
            let Some(mention) = crate::file_ref::format_file_mention(&rel, true, menu.quoted())
            else {
                return;
            };
            (mention, menu.row(), menu.start(), menu.end())
        };
        crate::file_ref::replace_span(&mut self.input, row, start, end, &mention);
        // Re-derive the token from the edited line instead of parsing the
        // mention text by hand: the caret-token grammar owns the `@`/quote
        // stripping, and `refresh_file_menu` re-anchors the menu's span and
        // drives the browser to the new query (`@src/` descends into `src/`).
        self.refresh_file_menu();
    }

    /// Esc: close the browser and remember the token so it stays closed
    /// until its text changes.
    fn dismiss_file_menu(&mut self) {
        if let Some(menu) = &self.file_menu {
            self.file_menu_dismissed = Some(crate::file_ref::token_tag(
                menu.quoted(),
                menu.token_query(),
            ));
        }
        self.file_menu = None;
    }

    /// Apply one classified [`Action`] — the only place key semantics touch
    /// app state, so `input::keymap` stays a pure table.
    fn dispatch(&mut self, action: Action, ctl: &Controller) {
        if matches!(
            action,
            Action::Insert(_)
                | Action::Newline
                | Action::Backspace
                | Action::DeleteForward
                | Action::DeleteWordBack
                | Action::KillToEnd
                | Action::KillToStart
                | Action::KillLine
                | Action::Undo
                | Action::Redo
                | Action::YankPaste
                | Action::SelectLeft
                | Action::SelectRight
                | Action::SelectUp
                | Action::SelectDown
                | Action::SelectWordLeft
                | Action::SelectWordRight
                | Action::SelectLineStart
                | Action::SelectLineEnd
        ) {
            // Text edits invalidate the drag-selection highlight: the cells it
            // covered no longer describe the same text.
            self.input_sel = None;
        }
        match action {
            Action::Insert(ch) => {
                self.input.insert_char(ch);
                self.slash_sel = 0;
            }
            Action::Newline => self.input.insert_newline(),
            Action::Enter => {
                // The queue editor owns enter: it saves the edited item
                // instead of sending it.
                if self.queue.edit.is_some() {
                    self.save_queue_edit(ctl);
                    return;
                }
                // An empty draft promotes the FIFO head into the active turn.
                if self.input.is_empty()
                    && self.pending_images.is_empty()
                    && !self.queue.rows.is_empty()
                {
                    self.send_queue_head_now(ctl);
                    return;
                }
                let menu = self.slash_matches();
                if !menu.is_empty() {
                    let entry = menu[self.slash_sel.min(menu.len() - 1)].clone();
                    self.accept_slash(&entry, ctl);
                } else {
                    self.submit_with(false, ctl);
                }
            }
            Action::TabComplete => {
                let menu = self.slash_matches();
                if !menu.is_empty() {
                    let entry = &menu[self.slash_sel.min(menu.len() - 1)];
                    self.input.set(
                        entry
                            .completion
                            .clone()
                            .unwrap_or_else(|| format!("/{} ", entry.name)),
                    );
                }
            }
            Action::Esc => self.handle_esc(ctl),
            Action::CtrlC => self.handle_ctrl_c(ctl),
            Action::Quit => self.handle_quit(),
            Action::ClearScrollback => self.clear_scrollback(),
            Action::ToggleTheme => {
                self.theme = self.theme.toggled();
                self.save_settings();
                self.show_tip(format!(
                    "{}: {} {}",
                    self.locale.tr("theme", "主题"),
                    self.active_palette_id,
                    self.theme.mode.as_str()
                ));
            }
            Action::CycleToolOutput => {
                self.transcript.tool_output = self.transcript.tool_output.cycle();
                let mode = self.transcript.tool_output;
                self.show_tip(match mode {
                    ToolOutput::Preview => self.locale.tr(
                        "tool output: preview · one card per call",
                        "工具输出：预览 · 每次调用一张卡片",
                    ),
                    ToolOutput::Full => self.locale.tr(
                        "tool output: full · every thought and result expanded",
                        "工具输出：全展开 · 思考与结果全部展开",
                    ),
                    ToolOutput::Summary => self.locale.tr(
                        "tool output: summary · one line per call",
                        "工具输出：摘要 · 每次调用一行",
                    ),
                });
            }
            Action::SendNow => {
                // While editing a queued prompt, submission chords save the
                // edited item in place rather than sending a duplicate prompt
                // and stranding `self.queue.edit`.
                if self.queue.edit.is_some() {
                    self.save_queue_edit(ctl);
                    return;
                }
                // Empty draft: the accelerated chord steers every queued
                // follow-up into the running turn, in FIFO order (harness's
                // empty-draft steer-all gesture). With a draft it resolves
                // against the busy-Enter preference.
                if self.input.is_empty()
                    && self.pending_images.is_empty()
                    && !self.queue.rows.is_empty()
                {
                    self.steer_all_queued(ctl);
                } else {
                    self.submit_with(true, ctl);
                }
            }
            Action::EditQueuedPrompt => self.open_queue_selector(),
            Action::AttachClipboard => self.clip_image("", ctl),
            Action::ModelPicker => self.open_model_picker(ctl),
            Action::CyclePermission => self.cycle_permission(ctl),
            Action::HistoryPrev => self.history_prev(),
            Action::HistoryNext => self.history_next(),
            Action::ScrollHalfUp => self.scroll_by(10),
            Action::ScrollHalfDown => self.scroll_by(-10),
            Action::PageUp => self.scroll_by(20),
            Action::PageDown => self.scroll_by(-20),
            Action::JumpTop => self.scroll_up = usize::MAX,
            Action::JumpTail => self.scroll_up = 0,
            Action::CursorLeft => self.input.move_left(),
            Action::CursorRight => self.input.move_right(),
            Action::CursorUp => {
                // ↑ at the draft's first visual row recalls the input history
                // (the editor stashes the draft first, so ↓ restores it).
                let before = self.input.cursor_char();
                self.input.move_up();
                if self.input.cursor_char() == before {
                    self.history_prev_from_draft();
                }
            }
            Action::CursorDown => self.input.move_down(),
            Action::WordLeft => self.input.word_left(),
            Action::WordRight => self.input.word_right(),
            Action::LineStart => self.input.line_start(self.composer_wrap_width),
            Action::LineEnd => self.input.line_end(self.composer_wrap_width),
            Action::Backspace => {
                // Deleting into an inline chip cuts the whole [image n]
                // token (and un-stages that image) instead of one bracket.
                if !self.delete_token_at(self.input.cursor_char(), true) {
                    self.input.backspace();
                }
            }
            Action::DeleteForward => {
                if !self.delete_token_at(self.input.cursor_char(), false) {
                    self.input.delete_forward();
                }
            }
            Action::DeleteWordBack => self.input.delete_word_back(),
            Action::Undo => {
                self.input.undo();
            }
            Action::Redo => {
                self.input.redo();
            }
            Action::KillToEnd => self.input.kill_to_end(self.composer_wrap_width),
            Action::KillToStart => self.input.kill_to_start(self.composer_wrap_width),
            Action::KillLine => self.input.kill_line(),
            Action::YankPaste => {
                self.input.paste_yank();
            }
            Action::SelectLeft => self.input.select_left(),
            Action::SelectRight => self.input.select_right(),
            Action::SelectUp => self.input.select_up(),
            Action::SelectDown => self.input.select_down(),
            Action::SelectWordLeft => self.input.select_word_left(),
            Action::SelectWordRight => self.input.select_word_right(),
            Action::SelectLineStart => self.input.select_line_start(),
            Action::SelectLineEnd => self.input.select_line_end(),
            Action::CopySelection => {
                // The composer's keyboard selection, then its mouse drag.
                if let Some(text) = self.input.selection_text() {
                    if !text.trim().is_empty() {
                        self.input.copy_selection_to_yank();
                        self.copy_text(&text);
                    }
                } else if let Some((a, b)) = self.input_selection_range() {
                    let text = self.input.chars_between(a, b);
                    if !text.trim().is_empty() {
                        self.copy_text(&text);
                    }
                }
            }
            Action::CutSelection => {
                let nothing = self.locale.tr(
                    "nothing to cut — select with shift+arrows, or drag in the box",
                    "无可剪切 —— 用 shift+方向键或直接在输入框里拖选",
                );
                // The composer's keyboard selection, then its mouse drag.
                if let Some(text) = self.input.selection_text() {
                    if !text.trim().is_empty() {
                        self.input.cut_selection_to_yank();
                        self.copy_text(&text);
                    } else {
                        self.show_tip(nothing);
                    }
                } else if let Some((a, b)) = self.input_selection_range() {
                    let text = self.input.chars_between(a, b);
                    if !text.trim().is_empty() {
                        self.input.delete_char_range(a, b);
                        self.input_sel = None;
                        self.copy_text(&text);
                    } else {
                        self.show_tip(nothing);
                    }
                } else {
                    self.show_tip(nothing);
                }
            }
        }
    }

    fn handle_permission_ask_key(&mut self, key: KeyEvent) {
        let n = self
            .permission_ask
            .as_ref()
            .map(|ask| ask.options.len().max(1))
            .unwrap_or(1);
        match key.code {
            KeyCode::Esc => self.finish_permission_ask(PermissionAskReply::Cancelled),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.finish_permission_ask(PermissionAskReply::Cancelled);
            }
            KeyCode::Up => {
                if let Some(ask) = &mut self.permission_ask {
                    ask.sel = ask.sel.checked_sub(1).unwrap_or(n - 1);
                }
            }
            KeyCode::Down => {
                if let Some(ask) = &mut self.permission_ask {
                    ask.sel = (ask.sel + 1) % n;
                }
            }
            KeyCode::Enter => {
                let id = self
                    .permission_ask
                    .as_ref()
                    .and_then(|ask| ask.options.get(ask.sel).map(|o| o.option_id.clone()));
                self.finish_permission_ask(match id {
                    Some(id) => PermissionAskReply::Selected(id),
                    None => PermissionAskReply::Cancelled,
                });
            }
            _ => {}
        }
    }

    /// `/delete`: the card that guards the permanent removal. The command
    /// itself never deletes — Enter on the card does.
    fn open_delete_confirm(&mut self) {
        if self.session_switch.is_some() {
            return;
        }
        self.confirm = Some(ConfirmOverlay {
            title: self.locale.tr("Delete this session?", "删除当前会话？").into(),
            detail: self
                .locale
                .tr(
                    "Session {id} and its saved files (snapshot log + queued prompts) are removed for good; a fresh session opens in its place.",
                    "会话 {id} 及其存档（快照日志 + 排队命令文件）将被永久删除，随后自动新开一个会话。",
                )
                .replace("{id}", &self.session_id),
            action: ConfirmAction::DeleteSession,
            // Cancel is preselected: Enter on a freshly opened card is safe.
            sel: 1,
        });
        self.needs_redraw = true;
    }

    fn handle_confirm_key(&mut self, key: KeyEvent, ctl: &Controller) {
        match key.code {
            KeyCode::Esc => self.confirm = None,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.confirm = None;
            }
            KeyCode::Up | KeyCode::Left | KeyCode::BackTab => {
                if let Some(confirm) = self.confirm.as_mut() {
                    confirm.sel = confirm.sel.checked_sub(1).unwrap_or(CONFIRM_ROWS - 1);
                }
            }
            KeyCode::Down | KeyCode::Right | KeyCode::Tab => {
                if let Some(confirm) = self.confirm.as_mut() {
                    confirm.sel = (confirm.sel + 1) % CONFIRM_ROWS;
                }
            }
            KeyCode::Enter => {
                let confirmed = self.confirm.as_ref().is_some_and(|card| card.sel == 0);
                let action = self.confirm.take().map(|card| card.action);
                if confirmed {
                    if let Some(action) = action {
                        self.run_confirm(action, ctl);
                    }
                }
            }
            _ => {}
        }
    }

    fn run_confirm(&mut self, action: ConfirmAction, ctl: &Controller) {
        match action {
            ConfirmAction::DeleteSession => {
                if self.session_switch.is_some() {
                    return;
                }
                self.session_switch = Some(SessionSwitch::Delete);
                ctl.send(Cmd::DeleteSession {
                    session_id: self.session_id.clone(),
                });
                self.show_tip(self.locale.tr("deleting session…", "正在删除会话…"));
            }
        }
    }

    fn handle_user_question_key(&mut self, key: KeyEvent) {
        let Some(ask) = self.user_question.as_mut() else {
            return;
        };
        let count = ask.question.options.len();
        match key.code {
            KeyCode::Esc => self.finish_user_question(None),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.finish_user_question(None);
            }
            KeyCode::Up => ask.sel = ask.sel.checked_sub(1).unwrap_or(count),
            KeyCode::Down => ask.sel = (ask.sel + 1) % (count + 1),
            KeyCode::Char(' ') if ask.question.multi_select && ask.sel < count => {
                ask.selected[ask.sel] = !ask.selected[ask.sel];
            }
            KeyCode::Backspace if ask.sel == count => {
                ask.custom.pop();
            }
            KeyCode::Enter => {
                let selected: Vec<String> = if ask.question.multi_select {
                    let mut labels: Vec<String> = ask
                        .question
                        .options
                        .iter()
                        .zip(&ask.selected)
                        .filter(|(_, selected)| **selected)
                        .map(|(option, _)| option.label.clone())
                        .collect();
                    if labels.is_empty() && ask.sel < count {
                        labels.push(ask.question.options[ask.sel].label.clone());
                    }
                    labels
                } else if ask.sel < count {
                    vec![ask.question.options[ask.sel].label.clone()]
                } else {
                    Vec::new()
                };
                let custom = (ask.sel == count && !ask.custom.trim().is_empty())
                    .then(|| ask.custom.trim().to_string());
                if selected.is_empty() && custom.is_none() {
                    return;
                }
                self.finish_user_question(Some(abylab_backend::UserQuestionReply {
                    selected,
                    custom,
                }));
            }
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                ask.sel = count;
                if ask.custom.chars().count() < 2000 {
                    ask.custom.push(ch);
                }
            }
            _ => {}
        }
    }

    fn finish_user_question(&mut self, answer: Option<abylab_backend::UserQuestionReply>) {
        if let Some(mut ask) = self.user_question.take() {
            if let Some(reply) = ask.reply.take() {
                let _ = reply.send(answer);
            }
        }
        while let Some(ask) = self.pending_user_questions.pop_front() {
            if ask.reply.as_ref().is_some_and(|reply| !reply.is_closed()) {
                self.user_question = Some(ask);
                break;
            }
        }
        self.needs_redraw = true;
    }

    fn open_permission_ask(
        &mut self,
        session: String,
        title: String,
        options: Vec<PermissionAskOption>,
        reply: tokio::sync::oneshot::Sender<PermissionAskReply>,
    ) {
        if reply.is_closed() {
            return;
        }
        if self
            .permission_ask
            .as_ref()
            .is_some_and(|ask| ask.reply.as_ref().is_some_and(|reply| reply.is_closed()))
        {
            self.finish_permission_ask(PermissionAskReply::Cancelled);
        }
        let sel = permission_ask_default_sel(&options);
        let ask = PermissionAskOverlay {
            session,
            title,
            sel,
            options,
            reply: Some(reply),
        };
        if self.permission_ask.is_some() {
            self.pending_permission_asks.push_back(ask);
        } else {
            self.permission_ask = Some(ask);
        }
        self.needs_redraw = true;
    }

    fn finish_permission_ask(&mut self, reply: PermissionAskReply) {
        if let Some(mut ask) = self.permission_ask.take() {
            if let Some(tx) = ask.reply.take() {
                let _ = tx.send(reply);
            }
        }
        while let Some(ask) = self.pending_permission_asks.pop_front() {
            if ask.reply.as_ref().is_some_and(|reply| !reply.is_closed()) {
                self.permission_ask = Some(ask);
                break;
            }
        }
        self.needs_redraw = true;
    }

    fn handle_picker_key(&mut self, key: KeyEvent, ctl: &Controller) {
        // The theme dialog owns dark/light too (its title advertises it):
        // ctrl+t flips the *previewed* pack's mode and keeps browsing, and
        // the preview maps carry both modes, so the toggle stays in-pack.
        if self
            .picker
            .as_ref()
            .is_some_and(|picker| picker.kind == PickerKind::Theme)
            && matches!(
                crate::input::classify(
                    &key,
                    crate::input::KeyCtx {
                        input_empty: self.input.is_empty(),
                        history_active: self.input.hist_pos.is_some(),
                    },
                ),
                Some(Action::ToggleTheme)
            )
        {
            self.dispatch(Action::ToggleTheme, ctl);
            return;
        }
        let Some(picker) = &mut self.picker else {
            return;
        };
        let kind = picker.kind;
        let n = picker.items.len().max(1);
        // Page keys jump a screenful of the open popup (rows recorded by the
        // draw pass); they never wrap, unlike ↑/↓.
        let page = self.picker_page_rows.max(1);
        let sel_before = picker.sel;
        match key.code {
            KeyCode::Esc => {
                self.picker = None;
                self.queue_delete_armed = None;
            }
            KeyCode::Up => picker.sel = picker.sel.checked_sub(1).unwrap_or(n - 1),
            KeyCode::Down => picker.sel = (picker.sel + 1) % n,
            KeyCode::PageUp => picker.sel = picker.sel.saturating_sub(page),
            KeyCode::PageDown => picker.sel = picker.sel.saturating_add(page).min(n - 1),
            KeyCode::Home => picker.sel = 0,
            KeyCode::End => picker.sel = n - 1,
            // The queue list deletes rows in place (two presses, like the
            // editor's ctrl+d): the highlighted row is the one it names.
            KeyCode::Char('d')
                if kind == PickerKind::Queue && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                let row = picker.items.get(picker.sel).map(|item| item.id.clone());
                if let Some(id) = row {
                    self.press_queue_delete(&id, ctl);
                }
            }
            // ctrl+enter is Send Now, the same chord the composer uses: on the
            // queue list it steers the highlighted row and keeps the list open,
            // so several rows can go in a row.
            KeyCode::Enter
                if kind == PickerKind::Queue
                    && key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER) =>
            {
                let index = picker
                    .items
                    .get(picker.sel)
                    .and_then(|item| item.id.parse::<u64>().ok())
                    .and_then(|id| self.queue.rows.iter().position(|prompt| prompt.id == id));
                if let Some(index) = index {
                    self.steer_queued(index, ctl);
                    // The steered row left the FIFO: rebuild the list on the row
                    // that took its place, and close it when nothing is left.
                    self.queue_delete_armed = None;
                    self.refresh_queue_picker();
                }
            }
            KeyCode::Enter => {
                let Some(item) = picker.items.get(picker.sel).cloned() else {
                    self.picker = None;
                    return;
                };
                let kind = picker.kind;
                self.picker = None;
                match kind {
                    PickerKind::Model => self.select_model(item, ctl),
                    PickerKind::Theme => self.select_palette(&item.id),
                    PickerKind::Permission => self.set_permission(item.id, ctl),
                    PickerKind::Session => self.load_acp_session(&item.id, ctl),
                    PickerKind::Queue => self.begin_queue_edit(&item.id, ctl),
                    PickerKind::Subagent => {
                        self.active_subagent = if item.id == self.session_id {
                            None
                        } else if self.subagents.iter().any(|view| view.id == item.id) {
                            Some(item.id)
                        } else {
                            None
                        };
                        self.scroll_up = 0;
                        self.sel = None;
                        // The ↥ jump cursor indexes the displayed transcript's
                        // cells; it must not carry a cell from another view.
                        self.prompt_jump_cell = None;
                        self.prompt_flash = None;
                        self.prompt_flash_lines = None;
                    }
                    PickerKind::Effort => {
                        // The driver validates and acks with `TuiOpDone` +
                        // `SessionBound`, which updates the chip and persists
                        // the confirmed effort instead of staging an unacked one.
                        let effort = item.id;
                        ctl.send(Cmd::SelectModel {
                            session_id: self.session_id.clone(),
                            provider: None,
                            model: None,
                            effort: Some(effort),
                        });
                    }
                }
            }
            _ => {}
        }
        // The theme dialog lives on its highlight: moving the selection
        // paints the row under it right away, without waiting for Enter.
        // Enter above still closes and commits (persisted preference), Esc
        // closes and `reconcile_theme_preview` puts the committed pack back.
        if kind == PickerKind::Theme
            && matches!(
                key.code,
                KeyCode::Up
                    | KeyCode::Down
                    | KeyCode::PageUp
                    | KeyCode::PageDown
                    | KeyCode::Home
                    | KeyCode::End
            )
            && self
                .picker
                .as_ref()
                .is_some_and(|picker| picker.kind == PickerKind::Theme && picker.sel != sel_before)
        {
            self.preview_picker_theme();
        }
        // Moving off an armed queue row disarms it: `ctrl+d` deletes what the
        // highlight is on, never a row the user has walked away from.
        if self
            .picker
            .as_ref()
            .is_some_and(|picker| picker.kind == PickerKind::Queue && picker.sel != sel_before)
            && self.queue_delete_armed.is_some()
        {
            self.queue_delete_armed = None;
            self.refresh_queue_picker();
        }
    }

    /// The wheel over an open picker walks its highlight (one notch = one
    /// ↑/↓ press), so the theme dialog previews the pack the wheel landed on.
    fn picker_scroll_by(&mut self, delta: i64) {
        let Some(picker) = &mut self.picker else {
            return;
        };
        let kind = picker.kind;
        let sel_before = picker.sel;
        let last = picker.items.len().saturating_sub(1);
        if delta < 0 {
            picker.sel = picker
                .sel
                .saturating_sub(delta.unsigned_abs() as usize)
                .min(last);
        } else {
            picker.sel = picker.sel.saturating_add(delta as usize).min(last);
        }
        self.needs_redraw = true;
        if kind == PickerKind::Theme
            && self
                .picker
                .as_ref()
                .is_some_and(|picker| picker.sel != sel_before)
        {
            self.preview_picker_theme();
        }
        // The wheel walks the queue list too, so it disarms an armed row the
        // same way ↑/↓ does.
        if kind == PickerKind::Queue
            && self.queue_delete_armed.is_some()
            && self
                .picker
                .as_ref()
                .is_some_and(|picker| picker.sel != sel_before)
        {
            self.queue_delete_armed = None;
            self.refresh_queue_picker();
            self.needs_redraw = true;
        }
    }

    fn open_subagent_switcher(&mut self) {
        let mut items = vec![PickerItem {
            id: self.session_id.clone(),
            label: self.locale.tr("main", "主会话").into(),
            meta: self.locale.tr("current session", "当前会话").into(),
            provider: None,
        }];
        items.extend(self.subagents.iter().map(|view| PickerItem {
            id: view.id.clone(),
            label: view.label.clone(),
            meta: if view.running {
                self.locale.tr("running", "运行中").into()
            } else {
                self.locale.tr("finished", "已完成").into()
            },
            provider: None,
        }));
        let current = self.active_subagent.as_deref().unwrap_or(&self.session_id);
        let current_index = items
            .iter()
            .position(|item| item.id == current)
            .unwrap_or(0);
        let sel = (current_index + 1) % items.len();
        self.picker = Some(Picker {
            kind: PickerKind::Subagent,
            title: self
                .locale
                .tr(
                    " agents · ↑/↓ select · enter open · esc close ",
                    " Agent · ↑/↓ 选择 · enter 打开 · esc 关闭 ",
                )
                .into(),
            sel,
            items,
        });
    }

    /// `⌥↑` — pick one queued prompt to edit (Martty's queue selector). The
    /// composer must be free: the chosen item is loaded into it. The same list
    /// deletes rows (`ctrl+d`), so it is also the place to drop a queued prompt
    /// you no longer mean to send.
    fn open_queue_selector(&mut self) {
        if self.queue.rows.is_empty() {
            self.show_tip(
                self.locale
                    .tr("no queued prompt to edit", "没有可编辑的排队命令"),
            );
            return;
        }
        if !self.input.is_empty() || !self.pending_images.is_empty() {
            self.show_tip(self.locale.tr(
                "send or clear the current draft before editing the queue",
                "编辑队列前请先发送或清空当前草稿",
            ));
            return;
        }
        // A fresh look at the queue: nothing is armed until ctrl+d asks here.
        self.queue_delete_armed = None;
        self.picker = self.queue_picker(None);
    }

    /// One queue-picker frame: rows in FIFO order, the item being edited marked,
    /// and the armed row saying so. `sel` "None" opens on the natural row — the
    /// item being edited, else the head — while `Some` keeps a highlight that
    /// already exists (a delete rebuilds the list under it).
    fn queue_picker(&self, sel: Option<usize>) -> Option<Picker> {
        if self.queue.rows.is_empty() {
            return None;
        }
        let editing = self.queue.edit.as_ref().map(|edit| edit.prompt_id);
        let items: Vec<PickerItem> = self
            .queue
            .rows
            .iter()
            .enumerate()
            .map(|(index, prompt)| {
                let id = prompt.id.to_string();
                let armed = self.queue_delete_armed.as_deref() == Some(id.as_str());
                let state = if armed {
                    self.locale.tr("ctrl+d deletes", "再按 ctrl+d 删除")
                } else if editing == Some(prompt.id) {
                    self.locale.tr("editing", "编辑中")
                } else {
                    self.locale.tr("queued", "排队中")
                };
                PickerItem {
                    id,
                    label: queue_prompt_summary(&prompt.blocks),
                    meta: format!("#{} · {state}", index + 1),
                    provider: None,
                }
            })
            .collect();
        let last = items.len() - 1;
        let sel = match sel {
            Some(sel) => sel.min(last),
            None => editing
                .and_then(|id| items.iter().position(|item| item.id == id.to_string()))
                .unwrap_or(0),
        };
        Some(Picker {
            kind: PickerKind::Queue,
            title: self
                .locale
                .tr(
                    " queued prompts · ↑/↓ · enter edit · ctrl+enter steer · ctrl+d delete · esc close ",
                    " 排队命令 · ↑/↓ · enter 编辑 · ctrl+enter 插话 · ctrl+d 删除 · esc 关闭 ",
                )
                .into(),
            sel,
            items,
        })
    }

    /// Rebuild the open queue picker in place: a delete moves every row, and the
    /// dialog stays open so the neighbor is one highlight away. The last delete
    /// closes it — an empty list is not a dialog.
    fn refresh_queue_picker(&mut self) {
        let Some(sel) = self
            .picker
            .as_ref()
            .filter(|picker| picker.kind == PickerKind::Queue)
            .map(|picker| picker.sel)
        else {
            return;
        };
        self.picker = self.queue_picker(Some(sel));
        if self.picker.is_none() {
            self.queue_delete_armed = None;
        }
    }

    /// Load one queued prompt back into the composer. The item keeps its FIFO
    /// slot (marked "editing") together with its original blocks: save
    /// replaces them, delete drops them, cancel leaves them alone — nothing
    /// can be sent twice.
    fn begin_queue_edit(&mut self, id: &str, _ctl: &Controller) {
        /// What the rebuild needs from one queued block: attachments cannot be
        /// cloned (only their payloads are cheap `Arc`s), and `stage_image`
        /// wants `&mut self`, so the item is read out before the borrow ends.
        enum Piece {
            Text(String),
            Image(String, String, String, Vec<u8>),
        }
        let Some((prompt_id, pieces)) = self
            .queue
            .rows
            .iter()
            .find(|prompt| prompt.id.to_string() == id)
            .map(|prompt| {
                let pieces: Vec<Piece> = prompt
                    .blocks
                    .iter()
                    .map(|block| match block {
                        StagedBlock::Text(text) => Piece::Text(text.clone()),
                        StagedBlock::Image(att) => Piece::Image(
                            att.name.clone(),
                            att.path.clone(),
                            att.media_type.clone(),
                            att.data.to_vec(),
                        ),
                    })
                    .collect();
                (prompt.id, pieces)
            })
        else {
            self.show_tip(
                self.locale
                    .tr("queued prompt already left the queue", "这条消息已离开队列"),
            );
            return;
        };
        // Rebuild the draft from the item's blocks. Images are staged afresh
        // (their tokens and the tray entries behind them are new), so the edit
        // owns its attachments outright and cancel can leave the queue alone.
        self.input.clear();
        for piece in pieces {
            match piece {
                Piece::Text(text) => self.input.insert_str(&text),
                Piece::Image(name, path, media_type, data) => {
                    self.stage_image(name, path, media_type, data, String::new())
                }
            }
        }
        self.queue.edit = Some(QueueEditState {
            prompt_id,
            delete_confirm: false,
        });
        self.reconcile_attachments();
        self.show_tip(self.locale.tr(
            "editing queued prompt · enter save · ctrl+d delete · esc cancel",
            "编辑排队命令 · enter 保存 · ctrl+d 删除 · esc 取消",
        ));
    }

    /// Enter while editing: replace the queued item with the edited draft.
    fn save_queue_edit(&mut self, ctl: &Controller) {
        let Some(edit) = self.queue.edit.as_ref() else {
            return;
        };
        let prompt_id = edit.prompt_id;
        let raw = self.input.buf().trim().to_string();
        if raw.is_empty() && self.pending_images.is_empty() {
            self.show_tip(self.locale.tr(
                "queued prompt cannot be empty · ctrl+d deletes it",
                "排队命令不能为空 · ctrl+d 可删除",
            ));
            return;
        }
        let blocks = if self.pending_images.is_empty() {
            vec![StagedBlock::Text(raw)]
        } else {
            self.take_staged_blocks()
        };
        let Some(index) = self
            .queue
            .rows
            .iter()
            .position(|prompt| prompt.id == prompt_id)
        else {
            self.finish_queue_edit();
            self.show_tip(
                self.locale
                    .tr("queued prompt already left the queue", "这条消息已离开队列"),
            );
            return;
        };
        let had_images = self.queue.rows[index]
            .blocks
            .iter()
            .any(|block| matches!(block, StagedBlock::Image(_)));
        self.queue.rows[index].blocks = blocks;
        let text = staged_text(&self.queue.rows[index].blocks);
        let images = self.queue.rows[index]
            .blocks
            .iter()
            .any(|block| matches!(block, StagedBlock::Image(_)));
        let action = if images || had_images {
            crate::bus::QueueAction::EditParts {
                text,
                blocks: prompt_blocks_from_staged(&self.queue.rows[index].blocks),
            }
        } else {
            crate::bus::QueueAction::Edit(text)
        };
        let item_id = self.queue.rows[index].id;
        self.repaint_prompt_echo(index);
        self.update_queue_row(item_id, action, ctl);
        self.finish_queue_edit();
        self.show_tip(
            self.locale
                .tr("queued prompt #{n} updated", "排队命令 #{n} 已更新")
                .replace("{n}", &(index + 1).to_string()),
        );
    }

    /// `ctrl+d` while editing: the first press arms, the second deletes.
    fn delete_queue_edit(&mut self, ctl: &Controller) {
        let Some(edit) = self.queue.edit.as_mut() else {
            return;
        };
        if !edit.delete_confirm {
            edit.delete_confirm = true;
            self.show_tip(self.locale.tr(
                "ctrl+d again deletes this queued prompt · esc cancels",
                "再按一次 ctrl+d 删除这条排队命令 · esc 取消",
            ));
            return;
        }
        let prompt_id = edit.prompt_id;
        let Some(index) = self
            .queue
            .rows
            .iter()
            .position(|prompt| prompt.id == prompt_id)
        else {
            self.finish_queue_edit();
            return;
        };
        // The editor closes before the drop: an idle client sends the next in
        // line, and the "queue paused for edit" guard must not hold it back.
        self.finish_queue_edit();
        self.drop_queued_prompt(index, ctl);
    }

    /// Delete one queued prompt for good: its echo leaves the timeline with it
    /// (the message was never sent), the counter follows, and an idle client
    /// sends the next in line. The editor's `ctrl+d` and the picker's land here.
    fn drop_queued_prompt(&mut self, index: usize, ctl: &Controller) {
        let Some(prompt) = self.queue.rows.remove(index) else {
            return;
        };
        self.withdraw_prompt_echo(&prompt.cells);
        self.queued = self.queue.rows.len();
        self.update_queue_row(prompt.id, crate::bus::QueueAction::Remove, ctl);
        self.show_tip(
            self.locale
                .tr("queued prompt #{n} deleted", "排队命令 #{n} 已删除")
                .replace("{n}", &(index + 1).to_string()),
        );
    }

    /// `ctrl+d` in the queue picker: the first press arms the highlighted row,
    /// the second deletes it — the same two-press idiom the editor's `ctrl+d`
    /// uses, and the same "what is under the highlight" rule.
    fn press_queue_delete(&mut self, id: &str, ctl: &Controller) {
        if self.queue_delete_armed.as_deref() != Some(id) {
            self.queue_delete_armed = Some(id.to_string());
            self.refresh_queue_picker();
            return;
        }
        self.queue_delete_armed = None;
        // A row whose item already left (a session switch, another client's
        // delete) is simply gone: the rebuild below shows the queue as it is.
        if let Some(index) = self
            .queue
            .rows
            .iter()
            .position(|prompt| prompt.id.to_string() == id)
        {
            self.drop_queued_prompt(index, ctl);
        }
        // The drop may have shipped the next item: the rows are rebuilt from
        // the queue as it stands, with the highlight on the row that took the
        // deleted one's place.
        self.refresh_queue_picker();
    }

    /// Take a queued prompt's echo out of the timeline.
    ///
    /// The prompt never left the client, so deleting it deletes its bubbles
    /// too: leaving them behind as `queued` (or as plain, delivered-looking
    /// prompts) would both be wrong. Removing cells shifts every index above
    /// them, so the transcript's own open-card maps and this client's cell
    /// bookkeeping — the queue, the pending steers, the `↥` jump — are remapped
    /// in the same step. The line selection is dropped: its anchors moved.
    fn withdraw_prompt_echo(&mut self, cells: &[usize]) {
        let _ = self.withdraw_prompt_echo_with_shift(cells);
    }

    fn withdraw_prompt_echo_with_shift(&mut self, cells: &[usize]) -> crate::transcript::CellShift {
        let shift = self.transcript.remove_cells(cells);
        self.remap_cell_indices(shift, None);
        shift
    }

    /// Repaint a queue row's bubbles from its blocks, replacing the cells the
    /// old wording owned. Returns the applied shift and new cell indices.
    fn repaint_cells_with_shift(
        &mut self,
        blocks: &[StagedBlock],
        cells: &[usize],
    ) -> (crate::transcript::CellShift, Vec<usize>) {
        let echo_blocks: Vec<crate::transcript::EchoBlock<'_>> = blocks
            .iter()
            .map(|block| match block {
                StagedBlock::Text(text) => crate::transcript::EchoBlock::Text(text),
                StagedBlock::Image(att) => crate::transcript::EchoBlock::Image {
                    name: &att.name,
                    path: &att.path,
                    data: &att.data,
                },
            })
            .collect();
        let echo = self
            .transcript
            .prompt_echo_cells(&echo_blocks, crate::transcript::Delivery::Queued);
        let (shift, painted) = self.transcript.replace_cells(cells, echo);
        self.remap_cell_indices(shift, None);
        (shift, painted)
    }

    /// Repaint one queued prompt's echo after an edit.
    ///
    /// The bubbles are painted from the item's blocks, so an edited item has to
    /// be repainted or the timeline keeps showing what the queue no longer
    /// holds. The bubbles stay where they were — the timeline shows the queue's
    /// FIFO order, and the `⌥↑` list numbers its rows the same way — and the
    /// blocks may well have changed shape (a text and an image swapped), so the
    /// run is replaced rather than rewritten cell by cell.
    fn repaint_prompt_echo(&mut self, index: usize) {
        let blocks = std::mem::take(&mut self.queue.rows[index].blocks);
        let run = std::mem::take(&mut self.queue.rows[index].cells);
        let echo = match blocks[..] {
            [] => Vec::new(),
            _ => {
                let echo_blocks: Vec<crate::transcript::EchoBlock<'_>> = blocks
                    .iter()
                    .map(|block| match block {
                        StagedBlock::Text(text) => crate::transcript::EchoBlock::Text(text),
                        StagedBlock::Image(att) => crate::transcript::EchoBlock::Image {
                            name: &att.name,
                            path: &att.path,
                            data: &att.data,
                        },
                    })
                    .collect();
                self.transcript
                    .prompt_echo_cells(&echo_blocks, crate::transcript::Delivery::Queued)
            }
        };
        let (shift, painted) = self.transcript.replace_cells(&run, echo);
        self.remap_cell_indices(shift, Some(index));
        self.queue.rows[index].cells = painted;
        self.queue.rows[index].blocks = blocks;
        self.needs_redraw = true;
    }

    /// Move this client's cell indices through one edit to the timeline: every
    /// queued prompt, the pending steers and the `↥` jump cursor. `skip` names
    /// the prompt whose run was just repainted — its indices come from the
    /// caller, not from the shift. The flash is dropped: its anchor may be
    /// stale.
    fn remap_cell_indices(&mut self, shift: crate::transcript::CellShift, skip: Option<usize>) {
        self.queue.remap(&shift, skip);
        self.prompt_jump_cell = self.prompt_jump_cell.and_then(|index| shift.map(index));
        self.prompt_flash = None;
        self.prompt_flash_lines = None;
        self.sel = None;
    }

    /// Leave edit mode: the draft (and the tray it resolved into) is dropped;
    /// the queued item keeps whatever it already had.
    fn finish_queue_edit(&mut self) {
        self.queue.edit = None;
        self.input.clear();
        self.pending_images.clear();
        self.reconcile_attachments();
    }

    /// Empty-draft Enter: promote the FIFO head into the active turn. While a
    /// turn runs this is the same steer the composer's ctrl+enter takes
    /// (interrupt + resend); idle it simply goes out now.
    /// Send Now with an empty draft: steer every queued follow-up into the
    /// running turn, in FIFO order.
    ///
    /// This is deepseek-harness's empty-draft accelerated chord, which flushes
    /// the host queue as `next-step` messages. With no turn to steer, nothing
    /// is invented: the head goes out as an ordinary prompt and the rest stay
    /// queued for the idle dispatcher (the harness reports this case silently).
    fn steer_all_queued(&mut self, ctl: &Controller) {
        if self.queue.edit.is_some() || self.queue.rows.is_empty() {
            return;
        }
        let running = matches!(self.state, RunState::Running) || self.prompt_pending;
        if !running {
            self.send_queue_head_now(ctl);
            return;
        }
        // Always index 0: each steer takes the head, so the FIFO order the
        // rows were shown in is the order the agent sees.
        let count = self.queue.rows.len();
        for _ in 0..count {
            self.steer_queued(0, ctl);
        }
        self.show_tip(
            self.locale
                .tr(
                    "steered {n} queued — lands at the next agent step",
                    "已将 {n} 条排队命令插入当前轮次，Agent 下一步会处理",
                )
                .replace("{n}", &count.to_string()),
        );
    }

    fn send_queue_head_now(&mut self, ctl: &Controller) {
        if self.queue.edit.is_some() {
            return;
        }
        // `turn_busy` counts this non-empty queue itself, so it cannot say
        // whether a turn is in flight; ask the run state directly. Idle (a
        // cancelled edit, a failed turn) sends the head as a plain prompt.
        let running = matches!(self.state, RunState::Running) || self.prompt_pending;
        if !running {
            // Nothing is running: the host owns delivery, so the head is
            // released through the steer channel, which admits it as the next
            // turn (and takes the row out of the FIFO on the way).
            self.steer_queued(0, ctl);
            return;
        }
        let Some(prompt) = self.queue.rows.remove(0) else {
            return;
        };
        self.queued = self.queue.rows.len();
        self.scroll_up = 0;
        let message_id = prompt.id;
        let wire = prompt_blocks_from_staged(&prompt.blocks);
        self.transcript.mark_prompt_steering(&prompt.cells);
        self.queue.steering.insert(
            message_id,
            PendingSteer {
                cells: prompt.cells,
                blocks: prompt.blocks,
            },
        );
        self.show_tip(self.locale.tr(
            "queue head sent now — lands at the next agent step",
            "已发送排队的第一条命令，Agent 下一步会处理",
        ));
        self.send_wire_prompt(wire, Some(message_id), ctl);
    }

    fn open_model_picker(&mut self, ctl: &Controller) {
        // Ask the driver for its catalog; seed the picker with the
        // stock presets meanwhile.
        ctl.send(Cmd::FetchCatalog);
        let mut items: Vec<PickerItem> = MODEL_PRESETS
            .iter()
            .map(|s| PickerItem {
                id: s.to_string(),
                label: s.to_string(),
                meta: String::new(),
                provider: None,
            })
            .collect();
        if !items.iter().any(|i| i.id == self.cfg.model) {
            items.insert(
                0,
                PickerItem {
                    id: self.cfg.model.clone(),
                    label: self.cfg.model.clone(),
                    meta: String::new(),
                    provider: None,
                },
            );
        }
        let sel = items
            .iter()
            .position(|i| i.id == self.cfg.model)
            .unwrap_or(0);
        self.picker = Some(Picker {
            kind: PickerKind::Model,
            title: self
                .locale
                .tr(
                    " model · enter select · esc close ",
                    " 模型 · enter 选择 · esc 关闭 ",
                )
                .into(),
            sel,
            items,
        });
    }

    fn open_effort_picker(&mut self, efforts: Vec<String>, default: Option<String>) {
        let mut items: Vec<PickerItem> = efforts
            .into_iter()
            .map(|e| {
                let is_default = default.as_deref() == Some(e.as_str());
                PickerItem {
                    id: e.clone(),
                    label: e,
                    meta: if is_default {
                        self.locale.tr("default", "默认").into()
                    } else {
                        String::new()
                    },
                    provider: None,
                }
            })
            .collect();
        if items.is_empty() {
            items = ["off", "low", "high", "max"]
                .iter()
                .map(|e| PickerItem {
                    id: e.to_string(),
                    label: e.to_string(),
                    meta: String::new(),
                    provider: None,
                })
                .collect();
        }
        self.picker = Some(Picker {
            kind: PickerKind::Effort,
            title: self
                .locale
                .tr(
                    " reasoning effort · enter select · esc close ",
                    " 推理强度 · enter 选择 · esc 关闭 ",
                )
                .into(),
            sel: 0,
            items,
        });
    }

    /// `/resume`: list this workspace's durable sessions in a picker.
    /// The abycore driver owns the workspace snapshot store.
    fn open_resume_picker(&mut self, ctl: &Controller) {
        ctl.send(Cmd::ListSessions { prefix: None });
        self.show_tip(self.locale.tr("listing sessions…", "正在列出会话…"));
    }

    /// Resume a durable session: replay its JSONL into the scrollback and
    /// point the next prompt at the same id — the runtime (or host dsh)
    /// keeps appending to the same log.
    fn reset_session_ui(&mut self) {
        self.session_switch = None;
        self.confirm = None;
        self.vim.reset_pending();
        self.reset_subagent_views();
        self.input.clear_prompt_history();
        self.transcript.clear();
        self.plan = None;
        self.todo_dialog = None;
        self.plan_chip = None;
        self.hover_plan_chip = false;
        self.prompt_jump_cell = None;
        self.prompt_flash = None;
        self.prompt_flash_lines = None;
        self.modes = Self::load_modes_cache(&self.cfg).unwrap_or_default();
        self.selected_model = None;
        self.session_title = None;
        self.queued = 0;
        self.queue.reset();
        self.prompt_pending = false;
        self.last_turn_outcome = None;
        self.unacked_outcome = None;
        // A different session reports its own preset; nothing of the old one's
        // request is in flight behind it.
        self.pending_permission = None;
        self.sel = None;
        self.state = RunState::Idle;
        self.run_started = None;
        self.scroll_up = 0;
        self.session_bound = false;
    }

    fn reset_subagent_views(&mut self) {
        self.subagents.clear();
        self.subagent_status.clear();
        self.active_subagent = None;
        if matches!(
            self.picker.as_ref().map(|picker| picker.kind),
            Some(PickerKind::Subagent)
        ) {
            self.picker = None;
        }
    }

    fn load_acp_session(&mut self, id: &str, ctl: &Controller) {
        if self.session_switch.is_some() || id == self.session_id {
            return;
        }
        // The old view and queue remain owned by the old session until ack.
        let after_turn = self.turn_busy();
        self.session_switch = Some(SessionSwitch::Resume(id.into()));
        ctl.send(Cmd::LoadSession {
            session_id: id.to_string(),
        });
        // The listing answers mid-turn (the driver serves store queries off
        // its turn loop), but a load needs that loop: say the turn has to end
        // instead of letting the tip imply the load is already running.
        let suffix = if after_turn {
            self.locale.tr(" (after this turn)", "（本轮结束后）")
        } else {
            ""
        };
        self.show_tip(format!(
            "{}{suffix}",
            self.locale
                .tr("session/load {n} …", "正在加载会话 {n} …")
                .replace("{n}", id)
        ));
        self.needs_redraw = true;
    }

    fn on_acp_session_list(
        &mut self,
        sessions: Vec<SessionListItem>,
        prefix: Option<String>,
        ctl: &Controller,
    ) {
        let skip = self.session_id.clone();
        let sessions: Vec<SessionListItem> =
            sessions.into_iter().filter(|s| s.id != skip).collect();
        if let Some(prefix) = prefix.as_deref().filter(|p| !p.is_empty()) {
            match unique_session_list_match(self.locale, &sessions, prefix) {
                Ok(id) => {
                    self.load_acp_session(&id, ctl);
                    return;
                }
                Err(msg) => {
                    self.transcript.push_notice(NoticeLevel::Warn, msg);
                    if sessions.is_empty() {
                        return;
                    }
                }
            }
        }
        if sessions.is_empty() {
            self.transcript.push_notice(
                NoticeLevel::Info,
                self.locale
                    .tr(
                        "no durable sessions for this workspace yet — finish a turn and /resume finds it",
                        "这个工作区还没有可恢复的会话 —— 完成一轮后，可用 /resume 查看",
                    )
                    .into(),
            );
            return;
        }
        let items: Vec<PickerItem> = sessions
            .iter()
            .map(|s| session_picker_row(&s.id, s.title.as_deref(), s.updated_at.as_deref()))
            .collect();
        self.picker = Some(Picker {
            kind: PickerKind::Session,
            title: self
                .locale
                .tr(
                    " resume session · {n} sessions · enter select · esc close ",
                    " 恢复会话 · {n} 个会话 · enter 选择 · esc 关闭 ",
                )
                .replace("{n}", &items.len().to_string()),
            sel: 0,
            items,
        });
    }

    /// The effective composition id: the advertised agent preset, else empty.
    fn select_model(&mut self, item: PickerItem, ctl: &Controller) {
        let model = item.id;
        let provider = item.provider;
        let provider_changed = provider
            .as_deref()
            .is_some_and(|candidate| candidate != self.cfg.provider);
        if model != self.cfg.model || provider_changed {
            self.cfg.model = model.clone();
            self.selected_model = Some(model.clone());
            if let Some(p) = &provider {
                self.cfg.provider = p.clone();
            }
            ctl.send(Cmd::SelectModel {
                session_id: self.session_id.clone(),
                provider,
                model: Some(model.clone()),
                effort: None,
            });
        }
        // Stage 2: offer efforts for the chosen model.
        ctl.send(Cmd::FetchEfforts {
            provider: self.cfg.provider.clone(),
            model: self.cfg.model.clone(),
        });
    }

    fn set_model(&mut self, model: String, ctl: &Controller) {
        let current = self.selected_model.as_deref().unwrap_or(&self.cfg.model);
        if model == current {
            return;
        }
        self.selected_model = Some(model.clone());
        ctl.send(Cmd::SelectModel {
            session_id: self.session_id.clone(),
            provider: None,
            model: Some(model),
            effort: None,
        });
    }

    /// grok: Shift+Tab cycles the permission preset.
    ///
    /// The step is measured from the last *request* (`pending_permission`), not
    /// the last ack. A turn holds the driver's command channel, so while one
    /// runs every press aims at a preset the host has not applied yet; stepping
    /// from the folded chip would make two presses inside one turn name the same
    /// target, and the driver drops the repeat as a no-op — the cycle would
    /// stall exactly when the reader is pressing it.
    fn cycle_permission(&mut self, ctl: &Controller) {
        let base = self
            .pending_permission
            .clone()
            .unwrap_or_else(|| self.current_permission().to_string());
        let idx = PERMISSION_PRESETS
            .iter()
            .position(|(p, _)| *p == base)
            .unwrap_or(0);
        let next = PERMISSION_PRESETS[(idx + 1) % PERMISSION_PRESETS.len()]
            .0
            .to_string();
        self.set_permission(next, ctl);
    }

    /// The effective permission preset: the folded `permission/preset` fact,
    /// or the trusted-directory default (danger-full-access) before the
    /// session reports.
    pub fn current_permission(&self) -> &str {
        self.modes
            .permission
            .as_deref()
            .unwrap_or("danger-full-access")
    }

    /// A preset as the chips spell it, in the reader's locale. One place, so
    /// the meta row, `/status` and the tips cannot drift apart on the same
    /// preset.
    pub fn permission_text(&self, preset: &str) -> String {
        if self.locale == Locale::Zh {
            match preset {
                "read-only" => return "只读".to_string(),
                "workspace-write" => return "工作区可写".to_string(),
                "danger-full-access" => return "完全访问".to_string(),
                _ => {}
            }
        }
        permission_label(preset)
    }

    /// Ask the host to switch this session's permission preset; the durable
    /// `permission/preset` event echoes back and folds the ⛨ chip, which is
    /// the whole confirmation — the switch itself stays out of the timeline.
    /// Before the first prompt the host stages the switch and applies it when
    /// the session is created; until a session is bound the chips are hidden,
    /// so a staged switch borrows the tip line to stay visible.
    ///
    /// A switch that has to wait says so. The chip cannot move until the echo
    /// lands, and a turn holds the channel to its end (`DriverHandle`), so a
    /// press taken mid-turn would otherwise look like a key that did nothing.
    fn set_permission(&mut self, preset: String, ctl: &Controller) {
        let label = self.permission_text(&preset);
        // Already asked for: the request is on its way and the host answers in
        // order, so a second one would only name the same preset again.
        if self.pending_permission.as_deref() == Some(preset.as_str()) {
            self.show_permission_tip(&label);
            return;
        }
        if self.pending_permission.is_none()
            && self.modes.permission.as_deref() == Some(preset.as_str())
        {
            self.show_tip(
                self.locale
                    .tr("permission already {n}", "权限已经是 {n}")
                    .replace("{n}", &label),
            );
            return;
        }
        ctl.send(Cmd::SetPermission {
            session_id: self.session_id.clone(),
            preset: preset.clone(),
        });
        self.pending_permission = Some(preset.clone());
        self.show_permission_tip(&label);
    }

    /// The one line a waiting switch gets: plain when the host can answer right
    /// away (the echo is the confirmation, so a bound idle session needs no
    /// tip), and named with its reason when it cannot.
    fn show_permission_tip(&mut self, label: &str) {
        if !matches!(self.state, RunState::Idle) {
            self.show_tip(
                self.locale
                    .tr(
                        "permission → {n} · applies after this turn",
                        "权限 → {n} · 这轮结束后生效",
                    )
                    .replace("{n}", label),
            );
        } else if !self.session_bound {
            self.show_tip(
                self.locale
                    .tr("permission → {n} …", "权限 → {n} …")
                    .replace("{n}", label),
            );
        }
    }

    /// `/permission` — the two stock presets with their meaning, the current
    /// one preselected (picker twin of the blind shift+tab cycle).
    fn open_permission_picker(&mut self) {
        let reported = self.modes.permission.clone();
        let current = self.current_permission().to_string();
        let items: Vec<PickerItem> = PERMISSION_PRESETS
            .iter()
            .map(|(id, _)| {
                let mark = if reported.as_deref() == Some(*id) {
                    format!(" · {}", self.locale.tr("current", "当前"))
                } else if reported.is_none() && *id == current {
                    format!(" · {}", self.locale.tr("default", "默认"))
                } else {
                    String::new()
                };
                PickerItem {
                    id: id.to_string(),
                    label: permission_label(id),
                    meta: format!(
                        "{}{mark}",
                        permission_desc(self.locale, id).unwrap_or_default()
                    ),
                    provider: None,
                }
            })
            .collect();
        let sel = items.iter().position(|i| i.id == current).unwrap_or(0);
        self.picker = Some(Picker {
            kind: PickerKind::Permission,
            title: self
                .locale
                .tr(
                    " permission · enter apply · esc close ",
                    " 权限 · enter 应用 · esc 关闭 ",
                )
                .into(),
            sel,
            items,
        });
    }

    fn handle_esc(&mut self, ctl: &Controller) {
        if let Some(loader) = &mut self.attachment_loader {
            loader.cancel();
        }
        if self.permission_ask.is_some() {
            self.finish_permission_ask(PermissionAskReply::Cancelled);
            return;
        }
        if self.picker.is_some() {
            self.picker = None;
            return;
        }
        if self.active_subagent.take().is_some() {
            self.scroll_up = 0;
            self.sel = None;
            self.prompt_jump_cell = None;
            self.prompt_flash = None;
            self.prompt_flash_lines = None;
            self.needs_redraw = true;
            return;
        }
        // A queued prompt loaded for editing leaves the item untouched. The
        // idle status that could ship the FIFO was already spent holding the
        // queue back, so cancelling the edit has to hand the head over now.
        if self.queue.edit.is_some() {
            self.finish_queue_edit();
            self.show_tip(
                self.locale
                    .tr("queued prompt edit cancelled", "已取消编辑排队命令"),
            );
            return;
        }
        // A lingering copy highlight is dismissed first (idle only — while
        // running, esc keeps its interrupt meaning and clears it in passing);
        // the composer's drag highlight follows the same rule.
        let had_input_sel = self.input_sel.take().is_some();
        if (self.sel.take().is_some() || had_input_sel) && matches!(self.state, RunState::Idle) {
            self.needs_redraw = true;
            return;
        }
        if self.input.buf().starts_with('/') && !self.slash_matches().is_empty() {
            self.input.clear();
            return;
        }
        match self.state {
            RunState::Running | RunState::Starting => {
                // Interrupting is a two-press chord, the shape ctrl+c quit
                // wears: a single stray esc must not throw away the turn in
                // flight. The first press arms and says so; a second one
                // inside the window cancels. The draft survives either way.
                let armed = self
                    .esc_armed
                    .take()
                    .is_some_and(|at| at.elapsed() <= DOUBLE_PRESS_WINDOW);
                if !armed {
                    self.esc_armed = Some(Instant::now());
                    self.show_tip(
                        self.locale
                            .tr("press esc again to interrupt", "再按一次 esc 中断本轮"),
                    );
                    return;
                }
                ctl.interrupt_now();
                ctl.send(Cmd::Interrupt {
                    session_id: self.session_id.clone(),
                });
                self.state_note = self.locale.tr("cancelling", "正在取消").into();
            }
            RunState::Idle => {
                // Esc clears the draft — inline [image n] chips live in it,
                // so staged images go with it (reconcile below).
                if !self.input.is_empty() {
                    let draft = self.input.buf().clone();
                    self.push_input_history(draft);
                    self.input.clear();
                    self.reconcile_attachments();
                    self.show_tip(
                        self.locale
                            .tr("draft cleared — ↑ recalls it", "草稿已清空 —— ↑ 可召回"),
                    );
                    return;
                }
                self.show_tip(self.locale.tr(
                    "esc — idle · press it twice while a turn runs to interrupt",
                    "esc —— 空闲；运行中连按两次中断本轮",
                ));
            }
        }
    }

    fn handle_ctrl_c(&mut self, _ctl: &Controller) {
        if let Some(loader) = &mut self.attachment_loader {
            loader.cancel();
        }
        if !self.input.is_empty() {
            // Clearing the draft never counts as the first press of the
            // double-Ctrl+C quit chord.
            self.ctrl_c_armed = None;
            let draft = self.input.buf().clone();
            self.push_input_history(draft);
            self.input.clear();
            self.reconcile_attachments();
            self.show_tip(
                self.locale
                    .tr("draft cleared — ↑ recalls it", "草稿已清空 —— ↑ 可召回"),
            );
            return;
        }
        let Some(remaining) = arm_quit_chord(&mut self.ctrl_c_armed) else {
            self.quit = true;
            return;
        };
        self.show_tip(if remaining == 1 {
            self.locale
                .tr("press ctrl+c again to exit", "再按一次 ctrl+c 退出")
                .to_string()
        } else {
            self.locale
                .tr(
                    "press ctrl+c {n} more times to exit while the agent is running",
                    "Agent 运行中：再按 {n} 次 ctrl+c 退出",
                )
                .replace("{n}", &remaining.to_string())
        });
    }

    /// `ctrl+q`: quitting is a two-press chord like the empty-draft `ctrl+c`,
    /// so a stray chord never kills the session mid-turn. The first press
    /// shows the tip and the second inside [`DOUBLE_PRESS_WINDOW`] quits. The
    /// slash-command `/quit` stays immediate: a typed command is deliberate.
    fn handle_quit(&mut self) {
        if arm_quit_chord(&mut self.quit_armed).is_none() {
            self.quit = true;
            return;
        }
        self.show_tip(
            self.locale
                .tr("press ctrl+q again to exit", "再按一次 ctrl+q 退出"),
        );
    }

    fn history_prev(&mut self) {
        if !self.input.is_empty() && self.input.hist_pos.is_none() {
            return; // grok: history opens from an empty prompt
        }
        if self.input.history.is_empty() {
            return;
        }
        let pos = match self.input.hist_pos {
            None => {
                self.input.stash = self.input.buf().clone();
                self.input.history.len() - 1
            }
            Some(0) => 0,
            Some(p) => p - 1,
        };
        self.input.hist_pos = Some(pos);
        self.input.set(self.input.history[pos].clone());
    }

    /// Recall history from a *non-empty* draft — ↑ at the draft's first visual
    /// row, or on a dismissed `/` line. Unlike [`Self::history_prev`] this one
    /// opens the history even while the draft holds text: the editor's stash
    /// keeps that draft, and `↓` past the newest entry restores it.
    fn history_prev_from_draft(&mut self) {
        if self.input.history.is_empty() {
            return;
        }
        if self.input.hist_pos.is_none() {
            self.input.stash = self.input.buf().clone();
        }
        let pos = match self.input.hist_pos {
            None => self.input.history.len() - 1,
            Some(0) => 0,
            Some(p) => p - 1,
        };
        self.input.hist_pos = Some(pos);
        self.input.set(self.input.history[pos].clone());
    }

    fn history_next(&mut self) {
        let Some(pos) = self.input.hist_pos else {
            return;
        };
        if pos + 1 >= self.input.history.len() {
            self.input.hist_pos = None;
            let stash = std::mem::take(&mut self.input.stash);
            self.input.set(stash);
        } else {
            self.input.hist_pos = Some(pos + 1);
            self.input.set(self.input.history[pos + 1].clone());
        }
    }

    fn accept_slash(&mut self, entry: &SlashEntry, ctl: &Controller) {
        if let Some(completion) = &entry.completion {
            self.input.set(completion.clone());
        }
        // A skill that declares an argument placeholder opens a form: the row
        // completes the line and waits. One that takes no arguments runs on the
        // spot, like every other argument pick.
        if entry.name == "skill" && self.skill_candidate_awaits_args(entry) {
            let line = format!("{} ", self.input.buf().trim_end());
            self.input.set(line);
            self.slash_sel = 0;
            return;
        }
        let line = self.input.buf().clone();
        let rest = line
            .strip_prefix('/')
            .and_then(|s| s.strip_prefix(entry.name.as_str()))
            .unwrap_or("")
            .trim()
            .to_string();
        self.input.clear();
        self.slash_sel = 0;
        self.run_slash(&entry.name, &rest, ctl);
    }

    pub fn run_slash(&mut self, name: &str, arg: &str, ctl: &Controller) {
        match name {
            "help" => self.push_help(),
            "keys" => self.push_keys(),
            "lang" => self.set_locale(arg),
            "login" => self.login(arg, ctl),
            "logout" => self.logout(ctl),
            "compact" => {
                ctl.send(Cmd::Compact);
            }
            "goal" => {
                ctl.send(Cmd::Goal {
                    arg: arg.to_string(),
                });
            }
            "clear" => self.clear_scrollback(),
            "quit" => self.quit = true,
            "theme" => self.apply_theme_arg(arg),
            "vim" => {
                let on = match arg {
                    "on" | "1" => true,
                    "off" | "0" => false,
                    _ => !self.vim.is_active(),
                };
                self.vim.set(on);
                self.show_tip(self.locale.tr(
                    "vim mode — i insert · esc normal · /vim off",
                    "vim 模式 — i 插入 · esc 返回 normal · /vim off 关闭",
                ));
            }
            "model" => {
                if arg.is_empty() {
                    self.open_model_picker(ctl);
                } else {
                    self.set_model(arg.to_string(), ctl);
                }
            }
            "new" => {
                if self.session_switch.is_some() {
                    return;
                }
                self.session_switch = Some(SessionSwitch::New);
                ctl.send(Cmd::NewSession);
                self.show_tip(self.locale.tr("session/new …", "正在新建会话…"));
            }
            "status" => self.open_status_dialog(),
            "skill" => self.invoke_skill(arg, ctl),
            "resume" => {
                if arg.is_empty() {
                    self.open_resume_picker(ctl);
                } else {
                    ctl.send(Cmd::ListSessions {
                        prefix: Some(arg.to_string()),
                    });
                    self.show_tip(self.locale.tr("listing sessions…", "正在列出会话…"));
                }
            }
            "delete" => self.open_delete_confirm(),
            "effort" => {
                if arg.is_empty() {
                    ctl.send(Cmd::FetchEfforts {
                        provider: self.cfg.provider.clone(),
                        model: self.cfg.model.clone(),
                    });
                } else {
                    ctl.send(Cmd::SelectModel {
                        session_id: self.session_id.clone(),
                        provider: None,
                        model: None,
                        effort: Some(arg.to_string()),
                    });
                }
            }
            "permission" => {
                if arg.is_empty() {
                    self.open_permission_picker();
                } else if let Some(preset) = normalize_permission(arg) {
                    self.set_permission(preset.to_string(), ctl);
                } else {
                    // Not a stock spelling — pass through for custom preset
                    // tables; the host lists what it knows on a miss.
                    self.set_permission(arg.to_string(), ctl);
                }
            }
            "image" => self.send_image(arg, ctl),
            "clip" => self.clip_image(arg, ctl),
            other => {
                self.transcript.push_notice(
                    NoticeLevel::Warn,
                    if self.locale == Locale::Zh {
                        format!("未知命令 /{other} — 使用 /help 查看命令")
                    } else {
                        format!("unknown command /{other} — /help lists commands")
                    },
                );
            }
        }
    }

    /// Startup guidance when no API key was detected: where to get one and
    /// how to store it. `/login` takes effect immediately (the driver
    /// rebuilds from its snapshot), so no restart is needed.
    ///
    /// The shape is the message: one sentence, the command alone in a fenced
    /// block (the renderer frames it into a card, which is the only thing the
    /// reader has to *do*), then a rule and the two storage facts as a footer.
    pub fn push_no_key_onboarding(&mut self) {
        let text = if self.locale == Locale::Zh {
            "\
## 还没有 API key

去 <https://platform.deepseek.com/> → API keys 创建一个并复制，然后粘进输入框
（存下立刻生效，不用重启）：

```
/login sk-xxxxxxxx
```

---

key 落在 `~/.abylab/.credentials.yaml`（0600，仅本用户可读）

`/status` 看它的来源 · `/logout` 删掉它 · `--api-key <key>` 只覆盖本次运行，不落盘"
                .to_string()
        } else {
            "\
## No API key yet

Create one at <https://platform.deepseek.com/> → API keys and paste it into the
composer (stored on the spot, no restart needed):

```
/login sk-xxxxxxxx
```

---

The key lands in `~/.abylab/.credentials.yaml` (0600, owner-only)

`/status` shows its source · `/logout` removes it · `--api-key <key>` overrides this run only"
                .to_string()
        };
        self.transcript.push_markdown(text);
        self.needs_redraw = true;
    }

    fn push_help(&mut self) {
        // A dialog, not a timeline entry: the border names it (`/help`), so
        // the body is the list itself — the same surface `/keys` uses.
        let text = if self.locale == Locale::Zh {
            "\
- enter · 发送；运行中{enter}（草稿为空时立即发送队首）
- ctrl+enter · 与 enter 相反：{chord}（老终端会退化成普通 enter）
- ⌥↑ · 排队命令：↑/↓ 选择 · enter 编辑 · ctrl+enter 立即插话 · 列表中 ctrl+d 连按两次删除 · esc 关闭
- ctrl+x · 剪切选区 · ctrl+shift+c · 复制选区
- esc · 连按两次中断本轮（保留草稿）；空闲时清除草稿
- ctrl+c · 有草稿先清除；无草稿时连按 2 次退出（不中断）
- ctrl+q · 退出：再按一次确认（手打 /quit 仍是立即退出）
- shift+tab · 切换权限（只读 → 工作区可写 → 完全访问，一轮结束后生效）· /permission 打开选择器
- ctrl+p · 打开模型选择器，然后选择推理强度
- /lang · 切换界面语言：/lang zh 或 /lang en
- /login · 保存 API key 到 aby 主目录，不回显明文
- /logout · 删除已保存的 API key
- /effort · 推理强度 · /permission 权限预设
- /vim · 切换 vim 模态编辑（/vim on|off，默认关闭）
- /resume · 恢复之前的会话
- /delete · 永久删除当前会话及其存档（快照 + 排队命令文件），随后自动新开一个会话
- /image · 暂存本地图片：/image ./pic.png [说明] · 也接受文件浏览器的 @路径（@../pics/a.jpg）
- /clip · 暂存剪贴板图片并弹出预览（⌫ 删除图片）· ctrl+v 同样可用
- !cmd · 在会话级本地 shell 中运行命令，不经过 Agent；初始目录为 workspace，cd/环境变量跨命令保留
- /<skill> · 手打的技能行由 Agent 注入技能正文（技能不进 / 菜单）
- /skill · 列出/调用本工作区的技能（`.agents/skills/`）：/skill <名字> [参数]；空格后是候选清单
- ctrl+o · 切换工具输出显示：摘要（默认）→ 预览 → 全展开 · ctrl+l · 清屏
- 编辑 · readline 组合键 + ⌘/⌥ 方向键 · 完整映射见 /keys
- 点击工具 · 展开/折叠 · 滚轮滚动对话
- pgup/pgdn · 翻页 · end 回到最新消息
- 鼠标拖动 · 选择并复制文本 · 双击复制单词

每轮会显示：流式思考与回答、工具调用与结果、注入上下文、Subagent 生命周期、
token 用量（含缓存命中）以及轮次结束原因。"
        } else {
            "\
- enter · send · while a turn runs: {enter} (an empty draft sends the queue head now)
- ctrl+enter · the opposite of enter: {chord} (legacy terminals fall back to plain enter)
- ⌥↑ · queued follow-ups: ↑/↓ select · enter edit · ctrl+enter steers one now · ctrl+d twice deletes a row · esc close
- ctrl+x · cut the selection · ctrl+shift+c · copy it
- esc · twice interrupts the running turn (draft survives) · clears the draft when idle
- ctrl+c · clear a draft; 2× quits with no draft (never interrupts)
- ctrl+q · quit: press again to confirm (typed /quit stays immediate)
- shift+tab · cycle permission (read only → workspace write → full access, takes effect after a turn) · /permission opens the preset picker
- ctrl+p · model picker → effort picker
- /effort · reasoning effort · /permission preset
- /vim · toggle vim modal editing (/vim on|off, off by default)
- /login · store the API key in the aby home (never echoed in full)
- /logout · remove the stored API key (a --api-key override keeps running)
- /resume · pick up a durable session — transcript replays, log continues
- /delete · permanently delete this session and its saved files (snapshot + queued prompts), then open a fresh one
- /image · stage a local image — /image ./pic.png [caption] · the browser's @path works too
- /clip · stage the clipboard image — its preview pops up (⌫ drops the chip) · /clip [caption] · ctrl+v also works
- !cmd · run in the session's local shell (not the agent); starts in the workspace, keeps cd/env across commands
- /<skill> · a hand-typed skill line — the agent injects the skill's body (skills never list under /)
- /skill · list or run this workspace's skills (`.agents/skills/`) — `/skill ` opens the catalog, Tab completes
- ctrl+o · cycle tool output: summary (default) → preview → full · ctrl+l · clear
- editing · readline chords + ⌘/⌥ arrows (ctrl+arrows elsewhere) · full map in /keys
- click tool · expand/collapse that tool · wheel scrolls the conversation
- pgup/pgdn · scroll · mouse wheel works · end follows the tail
- mouse drag · select text — copied on release · 2×click copies a word

Per turn: streamed reasoning, answer, tool calls with results, injected
context, subagent lifecycles, token usage (incl. cache hits), end reason."
        };
        // The gesture pair is live data: the persisted busy-Enter preference
        // decides which word each key gets.
        let text = text
            .replace("{enter}", self.enter.label(self.locale))
            .replace("{chord}", self.enter.flipped().label(self.locale));
        self.view_overlay = Some(ViewOverlay {
            title: self.locale.tr("Help", "帮助").to_string(),
            nodes: vec![crate::slots::TuiNode::Markdown {
                text,
                streaming: false,
            }],
            scroll: 0,
        });
    }

    fn push_keys(&mut self) {
        let text = crate::input::keymap::keys_markdown(
            self.locale == Locale::Zh,
            cfg!(target_os = "macos"),
        );
        self.view_overlay = Some(ViewOverlay {
            title: self.locale.tr("Keyboard shortcuts", "快捷键").to_string(),
            nodes: vec![crate::slots::TuiNode::Markdown {
                text,
                streaming: false,
            }],
            scroll: 0,
        });
    }

    /// Where the running client's API key comes from: an explicit `/login`,
    /// the environment, or nothing. `/help` points the `/login` docs here.
    fn credential_line(&self) -> String {
        if !self.cfg.has_credentials() {
            return "no api key — /login <apikey> stores one".to_string();
        }
        match self.cfg.credential_source() {
            Some(src) => format!("api key present · {src}"),
            None => "api key present".to_string(),
        }
    }

    /// `/status` as a local modal: run state, painter-owned ACP facts and the
    /// live counters the composer's stats dock used to carry. Like `/help` and
    /// `/keys` it is chrome, not conversation — the card's border names it, so
    /// the body carries bullets only and the timeline stays untouched.
    ///
    /// The live `/status` is also a Client Plugin command (`status-view`): with
    /// a Client tree the plugin's semantic overlay renders the same facts from
    /// `acpSessionStats.current()`. This arm serves runs without one (demo,
    /// standalone painter) and reads the local accumulator instead — the rows
    /// it shows are the ones the dock used to paint, so nothing is lost when
    /// the dock stays out of the frame.
    fn open_status_dialog(&mut self) {
        let state = match self.state {
            RunState::Idle => self.locale.tr("idle", "空闲").to_string(),
            RunState::Starting => self.locale.tr("starting", "启动中").to_string(),
            RunState::Running => self.locale.tr("running", "工作中").to_string(),
        };
        let perm = self
            .modes
            .permission
            .clone()
            .or_else(|| self.modes.sandbox.clone())
            .unwrap_or_else(|| self.current_permission().to_string());
        let perm_label = self.permission_text(&perm);
        let effort_line = self
            .modes
            .effort
            .as_deref()
            .map(|effort| format!("\n- effort · {effort}"))
            .unwrap_or_default();
        // Connection facts + the server banner when the runtime reported it.
        let mut text = format!("- state · {state}\n");
        // The live title rides the session row — it used to headline the
        // retired session card, and `/resume` lists the stored ones.
        let title = self
            .session_title
            .as_deref()
            .map(|title| format!(" · {title}"))
            .unwrap_or_default();
        text.push_str(&if self.session_bound {
            format!("- session · {}{title}\n", self.session_id)
        } else {
            "- session · unbound\n".to_string()
        });
        // The credential source rides here since the session card folded into
        // this one: `/help` still sends the `/login` reader to it.
        text.push_str(&format!("- credentials · {}\n", self.credential_line()));
        if let Some(server) = &self.server_info {
            text.push_str(&format!("- server · {server}\n"));
        }
        text.push_str(&format!(
            "- model · {}{}\n\
             - permission · {}\n\
             - plan · {}",
            self.cfg.model,
            effort_line,
            perm_label,
            if self.modes.plan { "on" } else { "off" },
        ));
        // The counter rows the composer dock used to render, in the same
        // bullet shape the other cards use. `usage.input` is total input
        // including cache reads, so the hit rate is a share of it.
        let u = self.transcript.usage;
        let s = self.transcript.stats;
        let cache_pct = if u.input > 0 {
            (u.cached as f64 / u.input as f64 * 100.0).round() as u64
        } else {
            0
        };
        text.push_str(&format!(
            "\n- tokens · ↑{} ↓{} · cache {}%\n\
             - turns · {} · steps · {}\n\
             - LLM · {} · tool · {}",
            fmt_tokens(u.input),
            fmt_tokens(u.output),
            cache_pct,
            s.turns,
            s.steps,
            fmt_duration(s.turn_millis.saturating_sub(s.tool_millis)),
            fmt_duration(s.tool_millis),
        ));
        if s.ttft_count > 0 {
            text.push_str(&format!(
                "\n- TTFT avg · {}",
                fmt_duration(s.ttft_total_millis.checked_div(s.ttft_count).unwrap_or(0))
            ));
        }
        self.view_overlay = Some(ViewOverlay {
            title: self.locale.tr("Status", "状态").to_string(),
            nodes: vec![crate::slots::TuiNode::Markdown {
                text,
                streaming: false,
            }],
            scroll: 0,
        });
    }

    /// `/skill` with no argument: what this workspace can invoke, and where
    /// each file lives (the same shape `/model` and `/permission` use for an
    /// empty argument). The catalog is discovered by the agent at startup, so
    /// the empty state names the directory instead of pretending the feature
    /// is missing.
    fn open_skills_dialog(&mut self) {
        let mut text = String::new();
        if self.skills.is_empty() {
            let dir = format!("{}/{SKILLS_DIR}", self.cfg.workspace);
            text.push_str(&format!(
                "- {}\n- {}\n",
                self.locale
                    .tr("no skills in this workspace", "本工作区没有技能"),
                match self.locale {
                    Locale::Zh => format!("技能放在 `{dir}/`：`<名字>.md` 或 `<名字>/SKILL.md`"),
                    Locale::En => {
                        format!("skills live in `{dir}/`: `<name>.md` or `<name>/SKILL.md`")
                    }
                },
            ));
            text.push_str(self.locale.tr(
                "A skill is a markdown file: optional `---` frontmatter with `name`, `description` and `input-hint`, then the instructions. abylab reads them at startup — restart after adding one.",
                "技能就是一个 markdown 文件：可选的 `---` frontmatter 写 `name`、`description`、`input-hint`，然后是正文指令。abylab 在启动时读取，加完要重启。",
            ));
        } else {
            for skill in &self.skills {
                let usage = match &skill.input_hint {
                    Some(hint) => format!("/{} {hint}", skill.name),
                    None => format!("/{}", skill.name),
                };
                let source = skill
                    .source
                    .as_deref()
                    .map(|path| format!("\n  `{path}`"))
                    .unwrap_or_default();
                text.push_str(&format!("- `{usage}` · {}{source}\n", skill.description));
            }
            text.push_str(self.locale.tr(
                "\nA skill line ships as a prompt; the agent injects that file's body. Skills never list under `/` — this catalog and `/skill ` candidates are the only place they show up.",
                "\n技能行会作为提示词发出，正文由 Agent 注入。技能不会出现在 / 菜单里：这里和 /skill 的习惯候选就是它们唯一的展示位置。",
            ));
        }
        self.view_overlay = Some(ViewOverlay {
            title: self.locale.tr("Skills", "技能").to_string(),
            nodes: vec![crate::slots::TuiNode::Markdown {
                text,
                streaming: false,
            }],
            scroll: 0,
        });
    }

    /// `/skill <name> [args]`: the same path a bare `/<name>` takes, with the
    /// name resolved client-side — the way to reach a skill whose name a
    /// builtin, or the menu's prefix rules, would otherwise swallow.
    fn invoke_skill(&mut self, arg: &str, ctl: &Controller) {
        let arg = arg.trim();
        if arg.is_empty() {
            self.open_skills_dialog();
            return;
        }
        let (name, rest) = match arg.split_once(char::is_whitespace) {
            Some((name, rest)) => (name, rest.trim()),
            None => (arg, ""),
        };
        if !self.skills.iter().any(|skill| skill.name == name) {
            let notice = match self.locale {
                Locale::Zh => format!("未知技能 {name} —— /skill 后打一个空格即可看到清单"),
                Locale::En => format!("unknown skill {name} — /skill then a space lists them"),
            };
            self.transcript.push_notice(NoticeLevel::Warn, notice);
            return;
        }
        let line = if rest.is_empty() {
            format!("/{name}")
        } else {
            format!("/{name} {rest}")
        };
        self.send_agent_text(line, ctl);
    }
}

/// Compact token count: `1234` → `1.2K`, `1_500_000` → `1.5M`.
pub(crate) fn fmt_tokens(value: u64) -> String {
    if value < 1000 {
        value.to_string()
    } else if value < 1_000_000 {
        format!("{:.1}K", value as f64 / 1000.0)
    } else {
        format!("{:.1}M", value as f64 / 1_000_000.0)
    }
}

/// Compact duration: `1500ms` → `1.5s`, `135_000ms` → `2m15s`.
pub(crate) fn fmt_duration(ms: u64) -> String {
    if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{}m{}s", ms / 60_000, (ms % 60_000) / 1000)
    }
}

impl App {
    /// Whether the draft is a built-in `/` command line. Commands execute
    /// immediately: they are never queued and never steered (harness keeps
    /// command lines on plain Send too).
    fn command_draft(&self) -> bool {
        let draft = self.input.buf().trim().to_string();
        let Some(rest) = draft.strip_prefix('/') else {
            return false;
        };
        let name = rest.split_whitespace().next().unwrap_or("");
        SLASH_COMMANDS.iter().any(|command| command.name == name)
    }

    /// Resolve one submission gesture against the busy-Enter preference.
    ///
    /// This is deepseek-harness's `resolveSubmitMode(busyEnter, running,
    /// gesture, steeringAvailable)` (`ui-conversation`'s submission policy):
    /// idle sessions send either way, and while a turn runs plain Enter uses
    /// the preference while the accelerated chord uses the other mode.
    fn submit_mode(&self, accelerated: bool) -> SubmitMode {
        if !self.turn_busy() || self.command_draft() {
            return SubmitMode::Send;
        }
        let preferred = if accelerated {
            self.enter.flipped()
        } else {
            self.enter
        };
        match preferred {
            crate::locale::EnterBehavior::Queue => SubmitMode::Queue,
            crate::locale::EnterBehavior::Steer => SubmitMode::Steer,
        }
    }

    /// One gesture, resolved: send, queue or steer.
    fn submit_with(&mut self, accelerated: bool, ctl: &Controller) {
        match self.submit_mode(accelerated) {
            // Queueing is what `submit` does with a busy turn; commands inside
            // it still run immediately.
            SubmitMode::Send | SubmitMode::Queue => self.submit(ctl),
            SubmitMode::Steer => self.send_now(ctl),
        }
    }

    fn submit(&mut self, ctl: &Controller) {
        if self.waiting_for_session_switch() {
            return;
        }
        let text = self.input.buf().trim().to_string();
        // Client namespaces don't take images — keep the chips editable
        // instead of silently dropping them.
        if !self.pending_images.is_empty() && text.starts_with('/') {
            self.show_tip(self.locale.tr(
                "send or delete the [image] chips first — /commands don't take images",
                "先发送或删除草稿里的 [image] 图片 —— / 命令不接收图片",
            ));
            return;
        }
        if let Some(cmdline) = text.strip_prefix('/') {
            let mut parts = cmdline.splitn(2, ' ');
            let name = parts.next().unwrap_or("").to_string();
            let arg = parts.next().unwrap_or("").trim().to_string();
            // A skill line ships as an ordinary prompt — the host's pre-step
            // boundary recognizes the leading /name and injects the body.
            // Builtins win a name; the menu never offered the skill rows, but
            // a hand-typed `/name` still resolves here.
            let builtin = SLASH_COMMANDS.iter().any(|c| c.name == name);
            if !builtin && self.skills.iter().any(|s| s.name == name) {
                self.input.history.push(text.clone());
                self.input.clear();
                self.send_agent_text(text, ctl);
                return;
            }
            self.push_input_history(text.clone());
            self.input.clear();
            self.run_slash(&name, &arg, ctl);
            return;
        }
        // Inline [image n] chips ride along with the prompt text (or send
        // alone): chip order = block order (图文交替).
        if !self.pending_images.is_empty() {
            self.input.history.push(self.input.buf().clone());
            let staged = self.take_staged_blocks();
            self.input.clear();
            self.send_staged(staged, ctl);
            return;
        }

        if text.is_empty() {
            return;
        }
        self.input.history.push(text.clone());
        self.input.clear();
        self.send_agent_text(text, ctl);
    }

    fn waiting_for_session_switch(&mut self) -> bool {
        if self.session_switch.is_none() {
            return false;
        }
        self.show_tip(self.locale.tr(
            "waiting for the session switch — your draft is kept",
            "正在等待会话切换，草稿已保留",
        ));
        true
    }

    /// Send raw text as an agent prompt (shared by submit and skill lines).
    /// While a turn runs the text joins the client's
    /// FIFO instead of the driver's channel, so `⌥↑` can still edit it.
    fn send_agent_text(&mut self, text: String, ctl: &Controller) {
        if self.waiting_for_session_switch() {
            return;
        }
        // The user is driving again: a restored queue no longer needs holding.
        let running = self.turn_busy();
        let cell = self.transcript.cells.len();
        self.transcript.push_user(
            text.clone(),
            if running {
                crate::transcript::Delivery::Queued
            } else {
                crate::transcript::Delivery::Delivered
            },
        );
        if running {
            let id = self.next_prompt_id();
            self.enqueue_prompt(id, vec![StagedBlock::Text(text.clone())], vec![cell]);
            ctl.send(Cmd::Queue {
                session_id: self.session_id.clone(),
                item_id: id,
                text,
            });
            // The tail hint names the escape hatch, which is whichever gesture
            // the busy-Enter preference left free.
            let template = match self.enter {
                crate::locale::EnterBehavior::Queue => self.locale.tr(
                    "queued ({n} waiting) — lands after this turn · ⌥↑ edits · ctrl+enter steers now",
                    "已排队（{n} 条等待）—— 本轮结束后送出 · ⌥↑ 编辑 · ctrl+enter 立即插话",
                ),
                crate::locale::EnterBehavior::Steer => self.locale.tr(
                    "queued ({n} waiting) — lands after this turn · ⌥↑ edits · ctrl+enter queues",
                    "已排队（{n} 条等待）—— 本轮结束后送出 · ⌥↑ 编辑 · ctrl+enter 排队",
                ),
            };
            self.show_tip(template.replace("{n}", &self.queued.to_string()));
            self.scroll_up = 0;
            return;
        }
        self.prompt_pending = true;
        self.state = RunState::Starting;
        self.run_started = Some(Instant::now());
        self.state_note = self
            .locale
            .tr("contacting runtime", "正在连接运行时")
            .into();
        self.scroll_up = 0;
        ctl.send(Cmd::Prompt {
            session_id: self.session_id.clone(),
            text,
        });
    }

    /// Is a turn in flight (or a prompt already handed over)? A runtime that is
    /// still *starting* with nothing in flight takes a prompt immediately —
    /// otherwise a first prompt could wait for an idle status that never comes.
    fn turn_busy(&self) -> bool {
        matches!(self.state, RunState::Running)
            || self.prompt_pending
            || !self.queue.rows.is_empty()
    }

    /// Queue one prompt behind the active turn and mark its echo cells.
    /// Show a row we just asked the host to queue. The driver's snapshot is the
    /// truth; this only closes the round trip for the picker and the counters.
    fn enqueue_prompt(&mut self, id: u64, blocks: Vec<StagedBlock>, cells: Vec<usize>) {
        self.queue.enqueue(id, blocks, cells);
        self.queued = self.queue.rows.len();
    }

    /// Record a composer entry in history while redacting `/login <apikey>`
    /// arguments so write-only secrets cannot be recalled onto the screen.
    fn push_input_history(&mut self, text: String) {
        let trimmed = text.trim_start();
        if let Some(rest) = trimmed.strip_prefix("/login") {
            if rest.chars().next().is_some_and(char::is_whitespace) && !rest.trim().is_empty() {
                self.input.history.push("/login".to_string());
                return;
            }
        }
        self.input.history.push(text);
    }

    fn clear_scrollback(&mut self) {
        self.transcript.clear();
        self.sel = None;
        // The cleared timeline took every echo with it: client-owned
        // cell indices now name nothing, and once new cells land they
        // would name a stranger's cell. Drop them; the queue items
        // themselves stay queued.
        for prompt in &mut self.queue.rows {
            prompt.cells.clear();
        }
        for steer in self.queue.steering.values_mut() {
            steer.cells.clear();
        }
        self.prompt_jump_cell = None;
        self.prompt_flash = None;
        self.prompt_flash_lines = None;
        self.transcript.push_notice(
            NoticeLevel::Info,
            self.locale.tr("scrollback cleared", "滚动区已清空").into(),
        );
    }

    /// Fold the driver's queue into the view.
    ///
    /// The host owns the FIFO, so its snapshots are the truth: rows are shown in
    /// the host's order, a row we have never seen (another client's, or a
    /// restore) is painted as a queued bubble, and a row the host no longer
    /// lists loses its echo. Local blocks are kept where we have them — the host
    /// only knows the wire text, while the composer's own row may carry images.
    fn fold_queue(&mut self, items: Vec<crate::bus::QueueRow>) {
        let mut next: VecDeque<QueuedPrompt> = VecDeque::new();
        for row in items {
            // A queue acknowledgement can arrive after the user promoted its
            // optimistic row to a steer. Its pending echo already exists.
            if self.queue.steering.contains_key(&row.item_id) {
                continue;
            }
            let existing = self
                .queue
                .rows
                .iter()
                .position(|prompt| prompt.id == row.item_id);
            match existing {
                Some(index) => {
                    let mut prompt = self
                        .queue
                        .rows
                        .remove(index)
                        .expect("index came from a position search");
                    if !staged_matches_queue(&prompt.blocks, &row) {
                        prompt.blocks = queued_blocks(&row);
                        let (shift, cells) =
                            self.repaint_cells_with_shift(&prompt.blocks, &prompt.cells);
                        for earlier in &mut next {
                            crate::queue_view::remap_cells(&mut earlier.cells, &shift);
                        }
                        prompt.cells = cells;
                        next.push_back(prompt);
                    } else {
                        next.push_back(prompt);
                    }
                }
                None => {
                    let blocks = queued_blocks(&row);
                    let cells =
                        self.paint_staged_echo(&blocks, crate::transcript::Delivery::Queued);
                    next.push_back(QueuedPrompt {
                        id: row.item_id,
                        blocks,
                        cells,
                    });
                }
            }
            if row.steering {
                if let Some(prompt) = next.back() {
                    self.transcript.mark_prompt_steering(&prompt.cells);
                }
            }
        }
        // Whatever the host no longer lists is gone: its echo goes with it.
        // Install `next` first so each withdrawal remaps `self.queue.rows`,
        // and remap the remaining unwithdrawn items in `kept` on every shift.
        let mut kept = std::mem::replace(&mut self.queue.rows, next);
        while let Some(prompt) = kept.pop_front() {
            let shift = self.withdraw_prompt_echo_with_shift(&prompt.cells);
            for remaining in &mut kept {
                crate::queue_view::remap_cells(&mut remaining.cells, &shift);
            }
        }
        self.queued = self.queue.rows.len();
    }

    /// The driver delivered one row: its echo is an ordinary user row now.
    fn claim_queue_row(&mut self, item_id: u64) {
        if let Some(prompt) = self.take_queue_row(item_id) {
            self.transcript.mark_prompt_delivered(&prompt.cells);
        }
        if let Some(pending) = self.queue.steering.remove(&item_id) {
            self.transcript.mark_prompt_delivered(&pending.cells);
        }
    }

    /// One row left the queue without being delivered: its echo goes with it.
    /// A pending steering row is not withdrawn — it is being delivered, and the
    /// steer's own settlement decides what happens to it.
    fn remove_queue_row(&mut self, item_id: u64) {
        if let Some(prompt) = self.take_queue_row(item_id) {
            self.withdraw_prompt_echo(&prompt.cells);
        }
    }

    /// Take one row out of the local mirror, if it is still there.
    fn take_queue_row(&mut self, item_id: u64) -> Option<QueuedPrompt> {
        let prompt = self.queue.take(item_id)?;
        self.queued = self.queue.rows.len();
        Some(prompt)
    }

    /// Ask the host to change one row.
    fn update_queue_row(&self, item_id: u64, action: crate::bus::QueueAction, ctl: &Controller) {
        ctl.send(Cmd::UpdateQueue {
            session_id: self.session_id.clone(),
            item_id,
            action,
        });
    }

    /// Steer one queued item into the running turn at its next step boundary.
    ///
    /// This is the per-row counterpart of the empty-draft chord and of
    /// deepseek-harness's QueueDock Steer button: the row leaves the FIFO, its
    /// bubble turns into a pending-steering row, and the driver settles it when
    /// the agent takes it (or puts it back when it cannot).
    fn steer_queued(&mut self, index: usize, ctl: &Controller) -> bool {
        let Some(prompt) = self.queue.rows.remove(index) else {
            return false;
        };
        self.queued = self.queue.rows.len();
        self.scroll_up = 0;
        let message_id = prompt.id;
        let wire = prompt_blocks_from_staged(&prompt.blocks);
        self.transcript.mark_prompt_steering(&prompt.cells);
        self.queue.steering.insert(
            message_id,
            PendingSteer {
                cells: prompt.cells,
                blocks: prompt.blocks,
            },
        );
        self.send_wire_prompt(wire, Some(message_id), ctl);
        true
    }

    /// Hand an idle prompt or a Send Now steer to the driver. Busy prompts
    /// enter the FIFO through `send_queued_wire` after their echo is enrolled
    /// in `prompt_queue`, so queue snapshots can match that echo by item id.
    fn send_wire_prompt(
        &mut self,
        blocks: Vec<crate::bus::PromptBlock>,
        steer: Option<u64>,
        ctl: &Controller,
    ) {
        // Keep the text summary for queue labels while image blocks travel
        // through the backend with the prompt.
        let text = blocks
            .iter()
            .filter_map(|block| match block {
                crate::bus::PromptBlock::Text(text) => Some(text.as_str()),
                crate::bus::PromptBlock::Image(_) => None,
            })
            .collect::<Vec<_>>()
            .join("");
        let has_image = blocks
            .iter()
            .any(|block| matches!(block, crate::bus::PromptBlock::Image(_)));
        let session_id = self.session_id.clone();
        match steer {
            Some(message_id) if has_image => ctl.send(Cmd::SteerParts {
                session_id,
                message_id,
                text,
                blocks,
            }),
            Some(message_id) => ctl.send(Cmd::Steer {
                session_id,
                message_id,
                text,
            }),
            None if has_image => ctl.send(Cmd::PromptParts { session_id, blocks }),
            None => ctl.send(Cmd::Prompt { session_id, text }),
        }
    }

    fn send_queued_wire(
        &self,
        item_id: u64,
        text: String,
        blocks: Vec<crate::bus::PromptBlock>,
        ctl: &Controller,
    ) {
        let session_id = self.session_id.clone();
        if blocks
            .iter()
            .any(|block| matches!(block, crate::bus::PromptBlock::Image(_)))
        {
            ctl.send(Cmd::QueueParts {
                session_id,
                item_id,
                text,
                blocks,
            });
        } else {
            ctl.send(Cmd::Queue {
                session_id,
                item_id,
                text,
            });
        }
    }

    /// `/image <path> [caption]` — stage a local raster in the composer; it is
    /// sent on the next Enter (caption becomes the prompt text).
    ///
    /// The path may be spelled the way the `@` browser inserts it
    /// (`@../pics/a.jpg`, `@"my pics/a.jpg"`): the mention marker and the
    /// quotes are composer grammar, not file name. A relative path resolves
    /// against the workspace — the root the browser listed and the agent's
    /// tools share (`Path::join` leaves absolute paths absolute).
    fn send_image(&mut self, arg: &str, _ctl: &Controller) {
        let (path, caption) = crate::file_ref::split_path_caption(arg);
        if path.is_empty() {
            self.show_tip(self.locale.tr(
                "/image needs a path — /image ./pic.png [caption]",
                "/image 需要路径 —— /image ./pic.png [说明]",
            ));
            return;
        }
        let Some(media_type) = media_type_for(&path) else {
            self.show_tip(self.locale.tr(
                "unsupported image — use .png .jpg .jpeg .webp .gif",
                "不支持的图片格式 —— 请用 .png .jpg .jpeg .webp .gif",
            ));
            return;
        };
        let _ = media_type;
        let file = std::path::Path::new(&self.cfg.workspace).join(&path);
        self.load_attachment(crate::attachment_loader::Source::File(file), caption);
    }

    fn clip_image(&mut self, caption: &str, _ctl: &Controller) {
        self.load_attachment(crate::attachment_loader::Source::Clipboard, caption.into());
    }

    fn load_attachment(&mut self, source: crate::attachment_loader::Source, caption: String) {
        if self.attachment_loader.is_none() {
            match crate::attachment_loader::Loader::new() {
                Ok(loader) => self.attachment_loader = Some(loader),
                Err(error) => {
                    self.show_tip(format!("image loader: {error}"));
                    return;
                }
            }
        }
        let loader = self.attachment_loader.as_mut().unwrap();
        loader.sync(&self.session_id, self.input.revision());
        match loader.submit(source, caption) {
            Ok(()) => self.show_tip(
                self.locale
                    .tr("loading image… · esc cancels", "正在加载图片… · esc 取消"),
            ),
            Err(error) => self.show_tip(error),
        }
    }

    fn poll_attachments(&mut self) {
        loop {
            let Some(loader) = &mut self.attachment_loader else {
                return;
            };
            loader.sync(&self.session_id, self.input.revision());
            let Some(result) = loader.poll() else {
                return;
            };
            match result {
                Ok(image) => self.stage_image(
                    image.name,
                    image.path,
                    image.media_type,
                    image.data,
                    image.caption,
                ),
                Err(error) => self.show_tip(error),
            }
            // Insertions by this loader belong to the same draft; keyboard
            // edits/replacements instead invalidate outstanding completions.
            self.attachment_loader
                .as_mut()
                .unwrap()
                .rebase(self.input.revision());
        }
    }

    /// Stage an image as an inline `[image N]` chip at the cursor; up to
    /// [`crate::attachments::MAX_STAGED`] ride the next Enter with the text.
    fn stage_image(
        &mut self,
        name: String,
        path: String,
        media_type: String,
        data: Vec<u8>,
        caption: String,
    ) {
        const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;
        if data.len() > MAX_IMAGE_BYTES
            || self
                .pending_images
                .iter()
                .map(|item| item.data.len())
                .sum::<usize>()
                + data.len()
                > MAX_IMAGE_BYTES
        {
            self.show_tip(self.locale.tr(
                "images exceed the 32 MiB inline limit — send fewer or smaller images",
                "图片超过 32 MiB 内联限制，请减少图片数量或压缩图片",
            ));
            return;
        }
        let (token, id) = match self
            .pending_images
            .add(self.locale, name, path, media_type, data)
        {
            Ok(att) => (att.token.clone(), att.id),
            Err(full) => {
                self.show_tip(full);
                return;
            }
        };
        if !caption.is_empty() {
            self.input.set(caption);
            self.input.insert_char(' ');
        } else if self.input.cursor_char() > 0
            && !self
                .input
                .buf()
                .chars()
                .nth(self.input.cursor_char() - 1)
                .is_none_or(char::is_whitespace)
        {
            self.input.insert_char(' ');
        }
        self.input.insert_str(&token);
        // The fresh image previews itself: the caret sits on its chip this
        // instant, but a caption typed next would walk off it, so the card is
        // pinned until the image leaves the draft.
        self.preview_pin = Some(id);
        self.show_tip(self.locale.tr(
            "image staged — ⌫ deletes its chip · its preview is up",
            "图片已暂存 —— ⌫ 删除图片 · 预览已弹出",
        ));
        self.needs_redraw = true;
    }

    /// Drain the tray and split the draft on chip spans, in reading order.
    fn take_staged_blocks(&mut self) -> Vec<StagedBlock> {
        self.reconcile_attachments();
        let buf = self.input.buf().clone();
        split_draft_into_staged_blocks(&buf, self.pending_images.drain())
    }

    fn next_prompt_id(&mut self) -> u64 {
        self.queue.allocate_id()
    }

    /// Echo staged blocks in the transcript (text and image thumbnails in
    /// draft order) and send one prompt whose ACP blocks match that order.
    /// Paint one staged prompt's echo — text bubbles and image thumbnails in
    /// draft order — and report the cell indices.
    fn paint_staged_echo(
        &mut self,
        staged: &[StagedBlock],
        delivery: crate::transcript::Delivery,
    ) -> Vec<usize> {
        let first_cell = self.transcript.cells.len();
        for block in staged {
            match block {
                StagedBlock::Text(text) => self.transcript.push_user(text.clone(), delivery),
                StagedBlock::Image(att) => self.transcript.push_image(
                    att.name.clone(),
                    String::new(),
                    att.path.clone(),
                    att.data.clone(),
                    delivery,
                ),
            }
        }
        (first_cell..self.transcript.cells.len()).collect()
    }

    fn emit_staged_prompt(
        &mut self,
        staged: Vec<StagedBlock>,
        delivery: crate::transcript::Delivery,
        steer_message_id: Option<u64>,
        ctl: &Controller,
    ) {
        let cells = self.paint_staged_echo(&staged, delivery);
        self.scroll_up = 0;
        if delivery == crate::transcript::Delivery::Queued {
            let id = self.next_prompt_id();
            let text = staged_text(&staged);
            let wire = prompt_blocks_from_staged(&staged);
            self.enqueue_prompt(id, staged, cells);
            self.send_queued_wire(id, text, wire, ctl);
            return;
        }
        // The wire form borrows the staged blocks (image payloads are `Arc`
        // clones), so a steer can hand the very same blocks to the pending
        // record for a deferred requeue.
        let wire = prompt_blocks_from_staged(&staged);
        if let Some(message_id) = steer_message_id {
            self.queue.steering.insert(
                message_id,
                PendingSteer {
                    cells,
                    blocks: staged,
                },
            );
        }
        self.send_wire_prompt(wire, steer_message_id, ctl);
    }

    /// Submit path for the staged tray: set run state / queue bookkeeping,
    /// then emit the interleaved prompt.
    fn send_staged(&mut self, staged: Vec<StagedBlock>, ctl: &Controller) {
        if staged.is_empty() {
            return;
        }
        let n = staged
            .iter()
            .filter(|b| matches!(b, StagedBlock::Image(_)))
            .count();
        let running = self.turn_busy();
        if running {
            self.show_tip(if n <= 1 {
                self.locale
                    .tr(
                        "image queued ({n} waiting) — lands after this turn",
                        "图片已排队（{n} 条等待）—— 本轮结束后送出",
                    )
                    .replace("{n}", &(self.queued + 1).to_string())
            } else {
                self.locale
                    .tr(
                        "{n} images queued — land after this turn",
                        "已排队 {n} 张图片 —— 本轮结束后送出",
                    )
                    .replace("{n}", &n.to_string())
            });
        } else {
            self.prompt_pending = true;
            self.state = RunState::Starting;
            self.run_started = Some(Instant::now());
            self.state_note = if n <= 1 {
                self.locale.tr("sending image", "正在发送图片").into()
            } else {
                self.locale
                    .tr("sending {n} images", "正在发送 {n} 张图片")
                    .replace("{n}", &n.to_string())
            };
        }
        let delivery = if running {
            crate::transcript::Delivery::Queued
        } else {
            crate::transcript::Delivery::Delivered
        };
        self.emit_staged_prompt(staged, delivery, None, ctl);
    }

    /// Send-now is steering: hand the message to the running turn, which takes
    /// it at its next step boundary. Nothing is cancelled — esc is the only
    /// cancellation path.
    fn send_now(&mut self, ctl: &Controller) {
        if self.waiting_for_session_switch() {
            return;
        }
        let raw = self.input.buf().trim().to_string();
        if !self.pending_images.is_empty() && raw.starts_with('/') {
            self.show_tip(self.locale.tr(
                "send or delete the [image] chips first — /commands don't take images",
                "先发送或删除草稿里的 [image] 图片 —— / 命令不接收图片",
            ));
            return;
        }
        let staged = if self.pending_images.is_empty() {
            if raw.is_empty() {
                return;
            }
            vec![StagedBlock::Text(raw)]
        } else {
            self.take_staged_blocks()
        };
        if staged.is_empty() {
            return;
        }
        let running = self.state == RunState::Running || self.prompt_pending || self.queued > 0;
        self.input.history.push(self.input.buf().clone());
        self.input.clear();
        // A running turn paints the echo as pending steering; an idle session
        // is just sending, so the bubble is an ordinary user row.
        let delivery = if running {
            crate::transcript::Delivery::Steering
        } else {
            crate::transcript::Delivery::Delivered
        };
        let has_images = staged.iter().any(|b| matches!(b, StagedBlock::Image(_)));
        if has_images {
            let n = staged
                .iter()
                .filter(|b| matches!(b, StagedBlock::Image(_)))
                .count();
            if running {
                self.show_tip(self.locale.tr(
                    "steered with image — lands at the next agent step",
                    "已插话（含图片），Agent 下一步会处理",
                ));
            } else {
                self.prompt_pending = true;
                self.state = RunState::Starting;
                self.run_started = Some(Instant::now());
                self.state_note = if n == 1 {
                    self.locale.tr("sending image", "正在发送图片").into()
                } else {
                    self.locale
                        .tr("sending {n} images", "正在发送 {n} 张图片")
                        .replace("{n}", &n.to_string())
                };
            }
            let steer_message_id = running.then(|| self.next_prompt_id());
            self.emit_staged_prompt(staged, delivery, steer_message_id, ctl);
        } else {
            let text = match staged.into_iter().next() {
                Some(StagedBlock::Text(t)) => t,
                _ => return,
            };
            let cell = self.transcript.cells.len();
            self.transcript.push_user(text.clone(), delivery);
            if running {
                self.show_tip(self.locale.tr(
                    "steered — lands at the next agent step",
                    "已插话，Agent 下一步会处理",
                ));
            } else {
                self.prompt_pending = true;
                self.state = RunState::Starting;
                self.run_started = Some(Instant::now());
            }
            self.scroll_up = 0;
            let message_id = if running {
                let message_id = self.next_prompt_id();
                self.queue.steering.insert(
                    message_id,
                    PendingSteer {
                        cells: vec![cell],
                        blocks: vec![StagedBlock::Text(text.clone())],
                    },
                );
                Some(message_id)
            } else {
                None
            };
            self.send_wire_prompt(vec![crate::bus::PromptBlock::Text(text)], message_id, ctl);
        }
    }

    /// Submit a prompt programmatically (used by DSH_TUI_AUTOPROMPT).
    pub fn auto_prompt(&mut self, text: &str, ctl: &Controller) {
        self.input.set(text.to_string());
        self.submit(ctl);
    }
}

pub fn timestamp() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(
        "{nanos:x}-{:x}-{:x}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// Slice `s` by display-cell range `[c0, c1)`: a char is included when its
/// cell span overlaps the range (so a double-width char straddling the
/// boundary is kept — matching what the highlight visually covers).
pub(crate) fn slice_by_cells(s: &str, c0: usize, c1: usize) -> String {
    let mut out = String::new();
    let mut w = 0usize;
    for ch in s.chars() {
        let cw = ch.width().unwrap_or(0).max(1);
        if w + cw > c0 && w < c1 {
            out.push(ch);
        }
        w += cw;
        if w >= c1 {
            break;
        }
    }
    out
}

/// The whitespace-delimited word covering display column `col` of `line`:
/// `(start_col, cell_width, word)`. `None` on whitespace or past the end.
pub(crate) fn word_span(line: &str, col: usize) -> Option<(usize, usize, String)> {
    let cw = |ch: char| ch.width().unwrap_or(0).max(1);
    let chars: Vec<char> = line.chars().collect();
    let mut w = 0usize;
    let mut hit = None;
    for (i, ch) in chars.iter().enumerate() {
        if col < w + cw(*ch) {
            hit = Some(i);
            break;
        }
        w += cw(*ch);
    }
    let i = hit?;
    if chars[i].is_whitespace() {
        return None;
    }
    let (mut a, mut b) = (i, i);
    while a > 0 && !chars[a - 1].is_whitespace() {
        a -= 1;
    }
    while b + 1 < chars.len() && !chars[b + 1].is_whitespace() {
        b += 1;
    }
    let start_col: usize = chars[..a].iter().copied().map(cw).sum();
    let width: usize = chars[a..=b].iter().copied().map(cw).sum();
    Some((start_col, width, chars[a..=b].iter().collect()))
}

#[cfg(test)]
mod resume_tests {
    use super::*;
    use std::path::PathBuf;

    fn test_app_with_root(root: &str, workspace: &str) -> (App, Controller) {
        let cfg = RuntimeConfig {
            messages: Default::default(),
            web: Default::default(),
            workspace: workspace.into(),
            home: root.into(),
            sessions_root: root.into(),
            provider: "deepseek-official".into(),
            model: "deepseek-v4-flash".into(),
            max_tokens: None,
            base_url: None,
            api_key: None,
            key_origin: None,
        };
        let mut app = App::new(Theme::dark(), cfg, "dsh-current".into());
        app.locale = crate::locale::Locale::En;
        (app, crate::controller::test_controller().0)
    }

    fn tmp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("dsh-resume-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    /// Leaving prints the session that was on screen — a `/resume` switch moves
    /// the id — plus the two ways back, in the interface language. No rules
    /// frame the band and no blank rows break it: four lines, all flush left.
    /// The resume command sits alone on its line, so selecting that line copies
    /// the command and nothing else.
    #[test]
    fn the_exit_notice_names_the_session_and_the_way_back() {
        let root = tmp_root("exit-notice");
        let (mut app, _demo_ctl) = test_app_with_root(root.to_str().unwrap(), "/w");
        for (locale, id) in [
            (Locale::En, "dsh-current"),
            (Locale::Zh, "aby-20250101-1200-a1b2"),
        ] {
            app.locale = locale;
            app.session_id = id.into();
            let notice = app.exit_notice();
            assert!(!notice.contains('─'), "the band carries no rules: {notice}");
            assert!(notice.contains(id), "{notice}");
            assert!(
                notice
                    .lines()
                    .any(|line| line == format!("abylab --session-id {id}")),
                "the resume command is alone on its line: {notice}"
            );
            assert!(notice.contains("/resume"), "{notice}");
            assert_eq!(
                notice.lines().count(),
                4,
                "the band is four lines, no blank rows: {notice}"
            );
            for line in notice.lines() {
                assert!(
                    !line.trim().is_empty() && line.trim_start() == line,
                    "every line is flush left: {line:?}"
                );
            }
        }
    }

    #[test]
    fn keys_slash_opens_a_local_modal_without_polluting_the_timeline() {
        let root = tmp_root("keys");
        let (mut app, _demo_ctl) = test_app_with_root(root.to_str().unwrap(), "/w");
        let (ctl, commands) = crate::controller::test_controller();
        let cells_before = app.transcript.cells.len();
        app.input.set("/keys".into());

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);

        assert_eq!(
            app.transcript.cells.len(),
            cells_before,
            "/keys is chrome and must not enter the conversation timeline"
        );
        assert!(app.view_overlay.is_some(), "/keys modal should open");
        let frame = crate::ui::dump_frame(&mut app, 100, 30);
        assert!(
            frame.contains("Keyboard shortcuts"),
            "modal title:\n{frame}"
        );
        assert!(frame.contains("ctrl+q"), "quit binding missing:\n{frame}");

        app.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE), &ctl);
        // 44 rows: the card keeps `DIALOG_MARGIN_Y` off the screen edges and
        // stops above the composer, so this tail needs a taller terminal than
        // the 30 rows the pre-margin card got away with.
        let frame = crate::ui::dump_frame(&mut app, 100, 44);
        assert!(
            frame.contains("shift+tab") && frame.contains("permission"),
            "permission binding missing:\n{frame}"
        );
        // The row names the whole ring. The chord is not a two-state toggle
        // (`PERMISSION_PRESETS` walks three), so a reader told
        // "workspace-write ⇄ full access" reads the 只读 press as a lost one.
        assert!(
            frame.contains("read only → workspace write → full access"),
            "the permission row must name every preset it cycles through:\n{frame}"
        );

        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &ctl);
        assert!(app.view_overlay.is_none(), "esc closes the local modal");
        assert!(
            matches!(
                commands.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ),
            "closing a builtin modal must not emit a plugin overlay event"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `/help` uses the same local modal as `/keys`: a dialog over the chat,
    /// never a timeline entry.
    #[test]
    fn help_slash_opens_a_local_modal_without_polluting_the_timeline() {
        let root = tmp_root("help");
        let (mut app, _demo_ctl) = test_app_with_root(root.to_str().unwrap(), "/w");
        let (ctl, commands) = crate::controller::test_controller();
        let cells_before = app.transcript.cells.len();
        app.input.set("/help".into());

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);

        assert_eq!(
            app.transcript.cells.len(),
            cells_before,
            "/help is chrome and must not enter the conversation timeline"
        );
        let overlay = app.view_overlay.as_ref().expect("/help modal should open");
        assert_eq!(overlay.title, "Help");
        // 44 rows: the card is scrollable, and the body has to reach `!cmd`.
        let frame = crate::ui::dump_frame(&mut app, 100, 44);
        assert!(frame.contains("Help · ↑↓/wheel scroll"), "modal:\n{frame}");
        assert!(frame.contains("ctrl+enter"), "binding missing:\n{frame}");
        assert!(frame.contains("!cmd"), "shell hint missing:\n{frame}");
        assert!(
            !frame.contains("## help"),
            "the border names the dialog — no repeated heading:\n{frame}"
        );
        // The card covers the middle of the screen, not the composer: the
        // draft well (and its placeholder) is still painted.
        assert!(
            frame.contains("Enter any command"),
            "composer well:\n{frame}"
        );

        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &ctl);
        assert!(app.view_overlay.is_none(), "esc closes the local modal");
        assert!(
            matches!(
                commands.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ),
            "closing a builtin modal must not emit a plugin overlay event"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn failed_session_switch_preserves_history_identity_and_draft() {
        for new_session in [false, true] {
            let root = tmp_root("failed-switch");
            let (mut app, _) = test_app_with_root(root.to_str().unwrap(), "/w");
            let (ctl, commands) = crate::controller::test_controller();
            let previous = app.session_id.clone();
            app.transcript.push_user(
                "original history".into(),
                crate::transcript::Delivery::Delivered,
            );
            if new_session {
                app.run_slash("new", "", &ctl);
                assert!(matches!(commands.try_recv(), Ok(Cmd::NewSession)));
            } else {
                app.load_acp_session("target", &ctl);
                assert!(
                    matches!(commands.try_recv(), Ok(Cmd::LoadSession { session_id }) if session_id == "target")
                );
            }
            app.input.set("unsent draft".into());
            app.submit(&ctl);
            app.send_now(&ctl);
            assert_eq!(app.input.buf(), "unsent draft");
            assert!(commands.try_recv().is_err(), "no prompts during a switch");
            app.handle(
                AppEvent::Ctl(CtlEvent::TuiOpFailed("unrelated operation".into())),
                &ctl,
            );
            assert!(
                app.session_switch.is_some(),
                "unrelated failures cannot acknowledge the switch"
            );
            app.handle(
                AppEvent::Ctl(CtlEvent::SessionSwitchFailed("cannot load target".into())),
                &ctl,
            );
            assert!(app.session_switch.is_none());
            assert_eq!(app.session_id, previous);
            assert!(app.session_bound);
            assert!(app.transcript.cells.iter().any(|cell| matches!(&cell.kind,
                crate::transcript::CellKind::User { text, .. } if text == "original history")));
            assert_eq!(app.input.buf(), "unsent draft");
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[test]
    fn delete_confirms_before_deleting_and_binds_the_fresh_session() {
        let root = tmp_root("delete-confirm");
        let (mut app, _demo_ctl) = test_app_with_root(root.to_str().unwrap(), "/w");
        let (ctl, commands) = crate::controller::test_controller();
        let previous = app.session_id.clone();

        app.run_slash("delete", "", &ctl);
        let card = app
            .confirm
            .as_ref()
            .expect("/delete opens the confirm card");
        assert_eq!(card.sel, 1, "cancel starts selected");
        assert!(
            card.detail.contains(&previous),
            "the card names the session"
        );
        assert!(card.detail.contains("snapshot"), "and what is removed");
        assert!(
            commands.try_recv().is_err(),
            "no command before the confirm"
        );

        // Esc cancels: nothing is sent, the session stays.
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &ctl);
        assert!(app.confirm.is_none());
        assert!(commands.try_recv().is_err());

        // Reopen, move off the safe row and confirm.
        app.run_slash("delete", "", &ctl);
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &ctl);
        assert_eq!(app.confirm.as_ref().unwrap().sel, 0);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);
        assert!(app.confirm.is_none());
        assert!(
            matches!(commands.try_recv(), Ok(Cmd::DeleteSession { session_id }) if session_id == previous)
        );

        // A switch is in flight: prompts wait instead of racing the delete.
        app.input.set("late draft".into());
        app.submit(&ctl);
        assert_eq!(app.input.buf(), "late draft");
        assert!(commands.try_recv().is_err(), "no prompt during the switch");

        // The driver acknowledges with a fresh id: the deleted view is gone.
        app.transcript.push_user(
            "deleted history".into(),
            crate::transcript::Delivery::Delivered,
        );
        app.handle(
            AppEvent::Ctl(CtlEvent::SessionBound {
                session_id: "aby-fresh".into(),
                notice: Some("session session deleted · fresh session".into()),
                model: None,
                effort: None,
            }),
            &ctl,
        );
        assert_eq!(app.session_id, "aby-fresh");
        assert!(app.session_switch.is_none());
        assert!(
            !app.transcript.cells.iter().any(|cell| matches!(&cell.kind,
                crate::transcript::CellKind::User { text, .. } if text == "deleted history")),
            "the old view is cleared"
        );
        assert!(
            app.transcript.cells.iter().any(|cell| matches!(&cell.kind,
                crate::transcript::CellKind::Notice { text, .. } if text.contains("deleted"))),
            "the driver's notice lands on the fresh view"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn delete_confirm_card_draws_both_choices_and_esc_closes_it() {
        let root = tmp_root("delete-card");
        let (mut app, _demo_ctl) = test_app_with_root(root.to_str().unwrap(), "/w");
        let (ctl, _commands) = crate::controller::test_controller();
        app.session_id = "aby-42".into();
        app.run_slash("delete", "", &ctl);

        let frame = crate::ui::dump_frame(&mut app, 100, 30);
        assert!(frame.contains("Delete this session?"), "card:\n{frame}");
        assert!(frame.contains("aby-42"), "names the session:\n{frame}");
        assert!(
            frame.contains("Delete permanently"),
            "confirm row:\n{frame}"
        );
        assert!(frame.contains("Cancel"), "cancel row:\n{frame}");
        assert!(frame.contains("esc cancel"), "keys hint:\n{frame}");
        // The composer stays readable under the card.
        assert!(frame.contains("Enter any command"), "composer:\n{frame}");

        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &ctl);
        assert!(app.confirm.is_none(), "esc closes the card");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn resume_ack_commits_the_view_and_never_moves_the_old_queue_to_the_new_session() {
        let root = tmp_root("switch-queue");
        let (mut app, _) = test_app_with_root(root.to_str().unwrap(), "/w");
        let (ctl, commands) = crate::controller::test_controller();
        let previous = app.session_id.clone();
        app.state = RunState::Running;
        app.send_agent_text("queued for old session".into(), &ctl);
        app.load_acp_session("target", &ctl);
        let sent: Vec<Cmd> = std::iter::from_fn(|| commands.try_recv().ok()).collect();
        assert!(
            sent.iter()
                .any(|cmd| matches!(cmd, Cmd::LoadSession { .. })),
            "{sent:?}"
        );
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::SessionStatus {
                session: previous.clone(),
                running: false,
            }),
            &ctl,
        );
        assert_eq!(app.session_id, previous);
        assert_eq!(app.queued, 1);
        assert!(
            commands.try_recv().is_err(),
            "idle must not dispatch through a pending switch"
        );
        app.handle(
            AppEvent::Ctl(CtlEvent::SessionBound {
                session_id: "target".into(),
                notice: None,
                model: None,
                effort: None,
            }),
            &ctl,
        );
        assert_eq!(app.session_id, "target");
        assert_eq!(app.queued, 0);
        assert!(app.transcript.cells.is_empty());
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::UserMessage {
                session: "target".into(),
                text: "restored history".into(),
            }),
            &ctl,
        );
        app.input.set("new draft".into());
        app.submit(&ctl);
        let sent: Vec<_> = commands.try_iter().collect();
        assert_eq!(
            sent.iter()
                .filter(|cmd| matches!(cmd, Cmd::Prompt { .. }))
                .count(),
            1
        );
        assert!(sent.iter().any(|cmd| matches!(cmd, Cmd::Prompt { session_id, text } if session_id == "target" && text == "new draft")));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_failed_switch_resumes_the_previous_sessions_queue() {
        let root = tmp_root("failed-switch-queue");
        let (mut app, _) = test_app_with_root(root.to_str().unwrap(), "/w");
        let (ctl, commands) = crate::controller::test_controller();
        let previous = app.session_id.clone();
        app.state = RunState::Running;
        app.send_agent_text("queued for old session".into(), &ctl);
        app.load_acp_session("target", &ctl);
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::SessionStatus {
                session: previous.clone(),
                running: false,
            }),
            &ctl,
        );
        app.handle(
            AppEvent::Ctl(CtlEvent::SessionSwitchFailed("cannot load target".into())),
            &ctl,
        );
        assert_eq!(app.session_id, previous);
        assert_eq!(app.queued, 1, "the row is still there to be sent");
        assert!(commands.try_iter().any(|cmd| matches!(cmd, Cmd::Queue { session_id, text, .. } if session_id == previous && text == "queued for old session")));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn resume_picker_lists_sessions_and_prefix_resolves() {
        let root = tmp_root("picker");
        let (mut app, ctl) = test_app_with_root(root.to_str().unwrap(), "/w");

        app.run_slash("resume", "", &ctl);
        // The driver-backed path: the SessionList rows open the picker.
        app.handle(
            AppEvent::Ctl(CtlEvent::SessionList {
                sessions: vec![crate::bus::SessionListItem {
                    id: "dsh-alpha".into(),
                    title: Some("fix failing tests".into()),
                    updated_at: None,
                }],
                prefix: None,
            }),
            &ctl,
        );
        let picker = app.picker.as_ref().expect("picker opens");
        assert!(matches!(picker.kind, PickerKind::Session));
        assert_eq!(picker.items[0].id, "dsh-alpha");
        // The human handle is the label; the meta carries the short id.
        assert_eq!(picker.items[0].label, "fix failing tests", "title as label");
        assert!(
            picker.items[0].meta.contains("dsh-alp"),
            "short id in meta: {}",
            picker.items[0].meta
        );
        assert!(
            picker.title.contains('1'),
            "picker title counts sessions: {}",
            picker.title
        );
        app.picker = None;

        // unique prefix resolves; unknown id warns and keeps the session
        app.run_slash("resume", "dsh-al", &ctl);
        app.handle(
            AppEvent::Ctl(CtlEvent::SessionList {
                sessions: vec![crate::bus::SessionListItem {
                    id: "dsh-alpha".into(),
                    title: None,
                    updated_at: None,
                }],
                prefix: Some("dsh-al".into()),
            }),
            &ctl,
        );
        assert_ne!(
            app.session_id, "dsh-alpha",
            "wait for the driver's acknowledgement"
        );
        app.handle(
            AppEvent::Ctl(CtlEvent::SessionBound {
                session_id: "dsh-alpha".into(),
                notice: None,
                model: None,
                effort: None,
            }),
            &ctl,
        );
        assert_eq!(app.session_id, "dsh-alpha");
        app.run_slash("resume", "nope", &ctl);
        assert_eq!(app.session_id, "dsh-alpha", "unknown prefix leaves session");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resume_with_no_sessions_notices_instead_of_picker() {
        let root = tmp_root("empty");
        let (mut app, ctl) = test_app_with_root(root.to_str().unwrap(), "/w");
        app.run_slash("resume", "", &ctl);
        assert!(app.picker.is_none(), "no picker without sessions");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn picker_page_keys_jump_a_screenful_and_home_end_pin_the_ends() {
        let root = tmp_root("page");
        let (mut app, ctl) = test_app_with_root(root.to_str().unwrap(), "/w");
        app.picker = Some(Picker {
            kind: PickerKind::Session,
            title: " resume session · 40 sessions · enter select · esc close ".into(),
            sel: 0,
            items: (0..40)
                .map(|i| PickerItem {
                    id: format!("s{i:02}"),
                    label: format!("session {i:02}"),
                    meta: String::new(),
                    provider: None,
                })
                .collect(),
        });
        // The draw pass records how many rows the popup shows; page keys
        // move exactly that far (a 10-row popup in this test).
        app.picker_page_rows = 10;

        let key = |app: &mut App, code: KeyCode| {
            app.handle_key(KeyEvent::new(code, KeyModifiers::NONE), &ctl);
        };

        key(&mut app, KeyCode::PageDown);
        assert_eq!(app.picker.as_ref().unwrap().sel, 10, "page down");
        key(&mut app, KeyCode::PageDown);
        assert_eq!(app.picker.as_ref().unwrap().sel, 20, "page down again");
        key(&mut app, KeyCode::End);
        assert_eq!(app.picker.as_ref().unwrap().sel, 39, "end pins the tail");
        key(&mut app, KeyCode::PageUp);
        assert_eq!(app.picker.as_ref().unwrap().sel, 29, "page up");
        key(&mut app, KeyCode::Home);
        assert_eq!(app.picker.as_ref().unwrap().sel, 0, "home pins the head");
        key(&mut app, KeyCode::PageUp);
        assert_eq!(
            app.picker.as_ref().unwrap().sel,
            0,
            "page up sticks at head"
        );
        key(&mut app, KeyCode::Up);
        assert_eq!(app.picker.as_ref().unwrap().sel, 39, "↑ still wraps");
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod selection_tests {
    use super::*;

    /// Unique session root per call — keeps the modes cache from leaking
    /// between tests and runs.
    fn fresh_root() -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "dsh-tui-sel-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed),
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir.to_string_lossy().into_owned()
    }

    fn view(lines: &[&str]) -> ChatView {
        ChatView {
            area: ratatui::layout::Rect::new(1, 0, 60, 10),
            top: 0,
            total: lines.len(),
            lines: lines.iter().map(|s| s.to_string()).collect(),
            owners: vec![None; lines.len()],
            images: Vec::new(),
        }
    }

    fn sel(a: (usize, usize), h: (usize, usize)) -> Selection {
        Selection {
            anchor: SelPoint {
                line: a.0,
                col: a.1,
            },
            head: SelPoint {
                line: h.0,
                col: h.1,
            },
        }
    }

    fn test_app() -> App {
        let cfg = RuntimeConfig {
            messages: Default::default(),
            web: Default::default(),
            workspace: "/tmp".into(),
            home: fresh_root(),
            sessions_root: fresh_root(),
            provider: "deepseek".into(),
            model: "deepseek-chat".into(),
            max_tokens: None,
            base_url: None,
            api_key: None,
            key_origin: None,
        };
        let (_tx, _rx) = std::sync::mpsc::channel::<AppEvent>();
        let mut app = App::new(crate::theme::Theme::dark(), cfg, "dsh-test".into());
        app.locale = crate::locale::Locale::En;
        app
    }

    #[test]
    fn slice_by_cells_handles_wide_chars() {
        assert_eq!(slice_by_cells("hello world", 6, 11), "world");
        // 选=2 cells: [0,2) 中=[2,4) 即=[4,6)
        assert_eq!(slice_by_cells("选中即copy", 2, 6), "中即");
        // a boundary-straddling wide char is kept
        assert_eq!(slice_by_cells("选中", 1, 3), "选中");
        assert_eq!(slice_by_cells("abc", 0, usize::MAX), "abc");
    }

    #[test]
    fn selection_text_joins_lines_and_orders_reverse_drags() {
        let mut app = test_app();
        app.chat_view = view(&["first line  ", "second", "third"]);
        // forward drag: line0 col6 → line2 col2 (inclusive)
        let fwd = app.selection_text(sel((0, 6), (2, 2)));
        assert_eq!(fwd, "line\nsecond\nthi");
        // dragging upward yields the same text
        let rev = app.selection_text(sel((2, 2), (0, 6)));
        assert_eq!(fwd, rev);
    }

    /// A click in the well places the caret at the clicked char; a drag arms
    /// the composer highlight, and releasing copies the covered text.
    #[test]
    fn clicking_and_dragging_in_the_well_places_the_caret_and_selects() {
        let mut app = test_app();
        app.input.set("hello world".into());
        // The well: rows 10..13, the draft starting in column 0.
        app.composer_area = Rect::new(0, 10, 40, 3);
        app.composer_wrap_width = 38;

        // Click on the 4th text column → char 3 (right of "hel").
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 3,
            row: 10,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.input.cursor_char(), 3, "the caret follows the click");
        assert!(app.input_selecting, "the click arms a drag");

        // Drag right to the 10th text column (cell 9), inclusive.
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 9,
            row: 10,
            modifiers: KeyModifiers::NONE,
        });
        let (a, b) = app.input_selection_range().expect("a drag covers text");
        assert_eq!(
            app.input.chars_between(a, b),
            "lo worl",
            "cells inclusive, either direction"
        );

        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 9,
            row: 10,
            modifiers: KeyModifiers::NONE,
        });
        assert!(!app.input_selecting);
        assert!(
            app.input_sel.is_some(),
            "the highlight survives the release (esc clears it)"
        );

        // Ctrl+X cuts the dragged range: the highlight goes with it.
        let (ctl, _commands) = crate::controller::test_controller();
        app.handle_key(
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
            &ctl,
        );
        assert_eq!(app.input.buf(), "held", "the selection was cut");
        assert!(app.input_sel.is_none(), "cut clears the highlight");
    }

    /// A click that never moves is a caret placement, not a selection, and a
    /// click outside the well dismisses a lingering highlight.
    #[test]
    fn a_caret_click_clears_the_highlight_and_outside_clicks_dismiss_it() {
        let mut app = test_app();
        app.input.set("hello".into());
        app.composer_area = Rect::new(0, 10, 40, 3);
        app.composer_wrap_width = 38;

        app.input_sel = Some(InputSel {
            anchor: (0, 0),
            head: (0, 3),
        });
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 1,
            row: 10,
            modifiers: KeyModifiers::NONE,
        });
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 1,
            row: 10,
            modifiers: KeyModifiers::NONE,
        });
        assert!(app.input_sel.is_none(), "a plain click is just a caret");
        assert_eq!(app.input.cursor_char(), 1);

        app.input_sel = Some(InputSel {
            anchor: (0, 0),
            head: (0, 3),
        });
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 39,
            row: 2,
            modifiers: KeyModifiers::NONE,
        });
        assert!(app.input_sel.is_none(), "outside the well dismisses it");
        assert!(!app.input_selecting);
    }

    #[test]
    fn chat_hit_maps_screen_cells_to_layout_lines() {
        let mut app = test_app();
        app.chat_view = view(&["a", "b", "c", "d"]);
        app.chat_view.top = 2;
        let p = app.chat_hit(3, 1).expect("inside pane");
        assert_eq!((p.line, p.col), (3, 2)); // top=2 + row 1, col 3-x(1)
        assert!(app.chat_hit(0, 0).is_none(), "left of pane");
        assert!(app.chat_hit(3, 10).is_none(), "below pane");
    }

    #[test]
    fn word_span_finds_word_under_column() {
        let (col, width, word) = word_span("run cargo test now", 6).expect("word");
        assert_eq!((col, width, word.as_str()), (4, 5, "cargo"));
        assert!(word_span("run cargo", 3).is_none(), "whitespace");
        assert!(word_span("run", 99).is_none(), "past end");
        let (col, width, word) = word_span("选中即复制 ok", 4).expect("cjk word");
        assert_eq!((col, width, word.as_str()), (0, 10, "选中即复制"));
    }

    #[test]
    fn tool_click_toggles_output_expansion() {
        let mut app = test_app();
        app.transcript.apply(crate::events::UiEvent::ToolCall {
            session: "dsh-test".into(),
            call_id: "c1".into(),
            name: "bash".into(),
            arguments: "{}".into(),
        });
        app.transcript.apply(crate::events::UiEvent::ToolResult {
            session: "dsh-test".into(),
            call_id: "c1".into(),
            is_error: false,
            text: "a\nb\nc\nd\ne\nf\ng\nh".into(),
            error: None,
        });
        app.chat_view.area = ratatui::layout::Rect::new(1, 0, 40, 10);
        app.chat_view.top = 0;
        app.chat_view.lines = vec!["tool line".into()];
        app.chat_view.owners = vec![Some(0)];

        assert_eq!(app.tool_at(2, 0), Some(0), "tool line owns its cell");
        assert!(!app.transcript.cells[0].expanded);
        app.toggle_tool(0);
        assert!(app.transcript.cells[0].expanded, "click expands");
        app.toggle_tool(0);
        assert!(!app.transcript.cells[0].expanded, "click collapses");
    }

    #[test]
    fn wheel_over_collapsed_tool_scrolls_the_transcript() {
        let mut app = test_app();
        app.transcript.apply(crate::events::UiEvent::ToolCall {
            session: "dsh-test".into(),
            call_id: "c1".into(),
            name: "bash".into(),
            arguments: "{}".into(),
        });
        app.transcript.apply(crate::events::UiEvent::ToolResult {
            session: "dsh-test".into(),
            call_id: "c1".into(),
            is_error: false,
            text: "a\nb\nc\nd\ne\nf\ng\nh".into(),
            error: None,
        });
        app.chat_view.area = ratatui::layout::Rect::new(1, 0, 40, 10);
        app.chat_view.top = 0;
        app.chat_view.lines = vec!["tool line".into()];
        app.chat_view.owners = vec![Some(0)];

        app.mouse_scroll(3, 2, 0);

        assert_eq!(app.scroll_up, 3, "tool cards must not swallow the wheel");
    }

    #[test]
    fn tool_click_in_a_child_view_targets_the_child_transcript() {
        let mut app = test_app();
        let mut transcript = Transcript::new("child-1".into());
        transcript.apply(crate::events::UiEvent::ToolCall {
            session: "child-1".into(),
            call_id: "c1".into(),
            name: "bash".into(),
            arguments: "{}".into(),
        });
        app.subagents.push(SubagentView {
            id: "child-1".into(),
            parent: "dsh-test".into(),
            label: "subagent 1".into(),
            running: true,
            transcript,
        });
        app.active_subagent = Some("child-1".into());

        app.toggle_tool(0);

        assert!(app.subagents[0].transcript.cells[0].expanded);
        assert!(app.transcript.cells.is_empty());
    }
}

#[cfg(test)]
mod mode_tests {
    use super::*;
    use crate::bus::SessionListItem;
    use std::sync::mpsc::Receiver;

    /// Unique session root per call — keeps the modes cache from leaking
    /// between tests and runs.
    fn fresh_root() -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "dsh-tui-mode-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed),
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir.to_string_lossy().into_owned()
    }

    fn test_cfg() -> RuntimeConfig {
        RuntimeConfig {
            messages: Default::default(),
            web: Default::default(),
            workspace: "/tmp".into(),
            home: fresh_root(),
            sessions_root: fresh_root(),
            provider: "deepseek-official".into(),
            model: "deepseek-v4-flash".into(),
            max_tokens: None,
            base_url: None,
            api_key: None,
            key_origin: None,
        }
    }

    fn test_app() -> (App, Controller, Receiver<AppEvent>) {
        let cfg = test_cfg();
        let (_tx, rx) = std::sync::mpsc::channel::<AppEvent>();
        let (ctl, _commands) = crate::controller::test_controller();
        let mut app = App::new(Theme::dark(), cfg, "dsh-test".into());
        app.locale = crate::locale::Locale::En;
        (app, ctl, rx)
    }

    #[test]
    fn mode_facts_cache_per_workspace_across_instances() {
        let cfg = test_cfg();
        let (_tx, _rx) = std::sync::mpsc::channel::<AppEvent>();
        let mut app = App::new(Theme::dark(), cfg.clone(), "s1".into());
        app.modes.approval = Some("ask".into());
        app.modes.permission = Some("workspace-write".into());
        app.modes.effort = Some("max".into());
        app.modes.plan = true;
        app.save_modes_cache();

        // A second instance in the same workspace boots with the cached
        // facts — except plan, which never carries over.
        let app2 = App::new(Theme::dark(), cfg.clone(), "s2".into());
        assert_eq!(app2.modes.approval.as_deref(), Some("ask"));
        assert_eq!(app2.modes.permission.as_deref(), Some("workspace-write"));
        assert_eq!(app2.modes.effort.as_deref(), Some("max"));
        assert!(!app2.modes.plan, "plan is per-session");

        // Another workspace in the same root stays untouched.
        let mut other = cfg;
        other.workspace = "/elsewhere".into();
        let app3 = App::new(Theme::dark(), other, "s3".into());
        assert!(app3.modes.permission.is_none(), "cache is per workspace");
    }

    /// A hand-edited or truncated cache must be repaired, not panic: indexing
    /// a non-object `workspaces` aborts the save path.
    #[test]
    fn a_malformed_modes_cache_is_repaired() {
        let cfg = test_cfg();
        let (_tx, _rx) = std::sync::mpsc::channel::<AppEvent>();
        let mut app = App::new(Theme::dark(), cfg.clone(), "s1".into());
        std::fs::write(App::modes_cache_path(&cfg), "{\"workspaces\": 3}").unwrap();

        app.modes.permission = Some("workspace-write".into());
        app.save_modes_cache();

        let text = std::fs::read_to_string(App::modes_cache_path(&cfg)).unwrap();
        let root: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert!(
            root["workspaces"].is_object(),
            "the cache was repaired: {text}"
        );
        assert!(
            !root["workspaces"][&cfg.workspace].is_null(),
            "this workspace's entry landed: {text}"
        );
    }

    /// The launch splash reports the four facts a user wants before the first
    /// prompt: build version, working directory, permission preset, model.
    /// A preset cached from an earlier run is what the splash names.
    #[test]
    fn splash_reports_version_cwd_permission_and_model() {
        let cfg = test_cfg();
        let (_tx, _rx) = std::sync::mpsc::channel::<AppEvent>();
        let mut app = App::new(Theme::dark(), cfg, "s1".into());
        app.locale = crate::locale::Locale::En;
        app.modes.permission = Some("workspace-write".into());
        app.modes.effort = Some("max".into());
        app.push_banner();

        assert_eq!(
            banner_facts(&app),
            vec![
                ("version".to_string(), env!("CARGO_PKG_VERSION").to_string()),
                ("cwd".to_string(), "/tmp".to_string()),
                ("permission".to_string(), "workspace-write".to_string()),
                (
                    "model".to_string(),
                    "deepseek-v4-flash · effort max".to_string()
                ),
            ]
        );

        // The labels follow the interface language; the values do not — the
        // one exception is the effort word, which is a label of its own.
        let mut zh = test_app().0;
        zh.locale = crate::locale::Locale::Zh;
        zh.modes.effort = Some("max".into());
        zh.push_banner();
        let facts = banner_facts(&zh);
        let labels: Vec<String> = facts.iter().map(|(l, _)| l.clone()).collect();
        assert_eq!(labels, ["版本", "工作目录", "权限", "模型"]);
        assert_eq!(
            facts[3].1, "deepseek-v4-flash · 推理强度 max",
            "zh names the effort"
        );
    }

    /// `/resume` mid-turn: the picker opens as soon as the driver's listing
    /// lands (the driver answers store queries off its turn loop), while the
    /// load itself waits for the turn and says so.
    #[test]
    fn resume_mid_turn_lists_now_and_says_when_the_load_lands() {
        let (mut app, ctl, _rx) = test_app();
        app.locale = Locale::Zh;
        app.state = RunState::Running;
        app.run_started = Some(std::time::Instant::now());
        assert!(app.turn_busy());

        app.run_slash("resume", "", &ctl);
        assert_eq!(
            app.tip.as_ref().map(|(text, _)| text.as_str()),
            Some("正在列出会话…")
        );
        assert!(app.picker.is_none(), "the picker waits for the listing");

        app.handle(
            AppEvent::Ctl(CtlEvent::SessionList {
                sessions: vec![crate::bus::SessionListItem {
                    id: "aby-1".into(),
                    title: Some("修复登录".into()),
                    updated_at: None,
                }],
                prefix: None,
            }),
            &ctl,
        );
        let picker = app.picker.as_ref().expect("the listing opens the picker");
        assert!(matches!(picker.kind, PickerKind::Session));
        assert_eq!(picker.items[0].id, "aby-1");

        // Picking one hands it to the driver, which is busy: the tip names the
        // wait instead of pretending the load already started.
        app.handle_picker_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);
        let tip = app
            .tip
            .as_ref()
            .map(|(text, _)| text.clone())
            .unwrap_or_default();
        assert!(tip.starts_with("正在加载会话 aby-1 …"), "{tip}");
        assert!(tip.ends_with("（本轮结束后）"), "{tip}");
    }

    /// `/lang` retells every timeline the app paints — the root one and each
    /// subagent's — so the next notice already speaks the new language, and a
    /// subagent that starts later is born in it.
    #[test]
    fn lang_switch_retells_the_timelines() {
        let (mut app, ctl, _rx) = test_app();
        app.locale = Locale::En;
        app.transcript.set_locale(Locale::En);
        app.apply_ui(crate::events::UiEvent::SubagentStarted {
            parent: "dsh-test".into(),
            child: "child-1".into(),
            label: None,
        });

        app.run_slash("lang", "zh", &ctl);
        assert_eq!(app.locale, Locale::Zh);

        app.apply_ui(crate::events::UiEvent::SessionTitle {
            session: "dsh-test".into(),
            title: "修复登录".into(),
        });
        app.apply_ui(crate::events::UiEvent::SessionTitle {
            session: "child-1".into(),
            title: "子会话".into(),
        });
        let notices = |tr: &crate::transcript::Transcript| -> Vec<String> {
            tr.cells
                .iter()
                .filter_map(|cell| match &cell.kind {
                    crate::transcript::CellKind::Notice { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect()
        };
        assert!(
            notices(&app.transcript).contains(&"会话 · 修复登录".to_string()),
            "{:?}",
            notices(&app.transcript)
        );
        let child = app
            .subagents
            .iter()
            .find(|view| view.id == "child-1")
            .expect("subagent view");
        assert!(
            notices(&child.transcript).contains(&"会话 · 子会话".to_string()),
            "{:?}",
            notices(&child.transcript)
        );

        // A subagent that starts after the switch is born in the new language.
        app.apply_ui(crate::events::UiEvent::SubagentStarted {
            parent: "dsh-test".into(),
            child: "child-2".into(),
            label: None,
        });
        app.apply_ui(crate::events::UiEvent::SessionTitle {
            session: "child-2".into(),
            title: "第二个".into(),
        });
        let fresh = app
            .subagents
            .iter()
            .find(|view| view.id == "child-2")
            .expect("second subagent view");
        assert!(
            notices(&fresh.transcript).contains(&"会话 · 第二个".to_string()),
            "the new timeline follows /lang: {:?}",
            notices(&fresh.transcript)
        );
    }

    /// Client-side command feedback speaks the interface language: the same
    /// commands an English session answers in English answer a Chinese one in
    /// Chinese (the values they carry stay identifiers).
    #[test]
    fn command_feedback_follows_the_interface_language() {
        let (mut app, ctl, _rx) = test_app();
        app.locale = Locale::Zh;
        let tip = |app: &App| app.tip.as_ref().map(|(text, _)| text.clone());

        app.run_slash("image", "", &ctl);
        assert_eq!(
            tip(&app).as_deref(),
            Some("/image 需要路径 —— /image ./pic.png [说明]")
        );

        app.run_slash("image", "./missing.mp3", &ctl);
        assert_eq!(
            tip(&app).as_deref(),
            Some("不支持的图片格式 —— 请用 .png .jpg .jpeg .webp .gif")
        );

        app.run_slash("theme", "nope", &ctl);
        assert_eq!(tip(&app).as_deref(), Some("未知主题包: nope"));
        let notices: Vec<String> = app
            .transcript
            .cells
            .iter()
            .filter_map(|cell| match &cell.kind {
                crate::transcript::CellKind::Notice { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            notices.contains(&"未知主题包 `nope`".to_string()),
            "{notices:?}"
        );

        app.run_slash("clear", "", &ctl);
        assert!(notices_tail(&app).contains(&"滚动区已清空".to_string()));

        // An empty store notices instead of opening a picker, in zh too.
        app.run_slash("resume", "", &ctl);
        app.handle(
            AppEvent::Ctl(CtlEvent::SessionList {
                sessions: vec![],
                prefix: None,
            }),
            &ctl,
        );
        assert!(
            notices_tail(&app).contains(
                &"这个工作区还没有可恢复的会话 —— 完成一轮后，可用 /resume 查看".to_string()
            ),
            "{:?}",
            notices_tail(&app)
        );
    }

    /// The notices currently in the timeline, newest last.
    fn notices_tail(app: &App) -> Vec<String> {
        app.transcript
            .cells
            .iter()
            .filter_map(|cell| match &cell.kind {
                crate::transcript::CellKind::Notice { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    /// The facts the splash cell carries, in paint order.
    fn banner_facts(app: &App) -> Vec<(String, String)> {
        app.transcript
            .cells
            .iter()
            .find_map(|cell| match &cell.kind {
                crate::transcript::CellKind::Banner { facts, .. } => Some(facts.clone()),
                _ => None,
            })
            .expect("splash banner")
    }

    #[test]
    fn selected_model_clears_once_a_turn_streams_on_it() {
        let (mut app, ctl, _rx) = test_app();
        app.set_model("deepseek-v4-pro".into(), &ctl);
        assert_eq!(app.selected_model.as_deref(), Some("deepseek-v4-pro"));
        // The next turn streams on the picked model → the pick is realized
        // and the stream fact takes over.
        app.transcript.last_model = Some("deepseek-v4-pro".into());
        app.handle(AppEvent::Ctl(CtlEvent::TuiOpDone("noop".into())), &ctl);
        assert_eq!(
            app.selected_model, None,
            "realized pick defers to the stream"
        );
    }

    #[test]
    fn effort_switch_waits_for_session_bound_instead_of_staging_unacked_values() {
        let (mut app, ctl, _rx) = test_app();
        app.modes.effort = Some("high".into());

        // Typing an invalid or unconfirmed effort does not overwrite the chip.
        app.run_slash("effort", "bogus", &ctl);
        assert_eq!(app.modes.effort.as_deref(), Some("high"));

        // Selecting from the effort picker also waits for the driver's bind.
        app.open_effort_picker(vec!["off".into(), "low".into()], None);
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &ctl);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);
        assert_eq!(app.modes.effort.as_deref(), Some("high"));

        // Once the driver confirms via SessionBound, the chip updates.
        app.handle(
            AppEvent::Ctl(CtlEvent::SessionBound {
                session_id: app.session_id.clone(),
                notice: None,
                model: Some(app.cfg.model.clone()),
                effort: Some("low".into()),
            }),
            &ctl,
        );
        assert_eq!(app.modes.effort.as_deref(), Some("low"));
    }

    #[test]
    fn rejected_model_switch_clears_stale_selected_model_and_allows_revert() {
        let (mut app, _ctl, _rx) = test_app();
        let (ctl, commands) = crate::controller::test_controller();
        app.cfg.model = "deepseek-flash".into();

        // Switching to B and immediately back to A before SessionBound must send
        // both commands instead of dropping A as a no-op against stale cfg.model.
        app.set_model("deepseek-v4-pro".into(), &ctl);
        app.set_model("deepseek-flash".into(), &ctl);
        let sent: Vec<String> = std::iter::from_fn(|| commands.try_recv().ok())
            .filter_map(|cmd| match cmd {
                Cmd::SelectModel { model, .. } => model,
                _ => None,
            })
            .collect();
        assert_eq!(sent, ["deepseek-v4-pro", "deepseek-flash"]);

        // If the driver re-binds the live model after a rejected switch, the
        // mismatched selected_model is cleared.
        app.set_model("nonexistent".into(), &ctl);
        assert_eq!(app.selected_model.as_deref(), Some("nonexistent"));
        app.handle(
            AppEvent::Ctl(CtlEvent::SessionBound {
                session_id: app.session_id.clone(),
                notice: None,
                model: Some("deepseek-flash".into()),
                effort: None,
            }),
            &ctl,
        );
        assert_eq!(app.cfg.model, "deepseek-flash");
        assert_eq!(app.selected_model, None);
    }

    #[test]
    fn slash_menu_offers_the_client_language_switch() {
        let (mut app, _ctl, _rx) = test_app();
        app.input.set("/lang".into());

        let matches = app.slash_matches();

        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].name, "lang");
        assert_eq!(matches[0].usage, "/lang [zh|en]");
    }

    /// `/vim` was dispatch-only — typing it worked, but the `/` menu never
    /// listed it. Both halves are pinned here: the row exists (with its
    /// localized description) and the bare command still toggles.
    #[test]
    fn slash_menu_offers_the_vim_toggle() {
        let (mut app, ctl, _rx) = test_app();
        app.input.set("/vim".into());

        let matches = app.slash_matches();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].name, "vim");
        assert_eq!(matches[0].usage, "/vim [on|off]");
        assert_eq!(matches[0].desc, "toggle vim modal editing in the composer");

        app.locale = crate::locale::Locale::Zh;
        assert_eq!(
            app.slash_matches()[0].desc,
            "切换 vim 模态编辑（默认关闭）",
            "the menu uses the zh description"
        );

        app.run_slash("vim", "", &ctl);
        assert!(app.vim.is_active(), "a bare /vim toggles it on");
        app.run_slash("vim", "off", &ctl);
        assert!(!app.vim.is_active(), "/vim off turns it off");
    }

    #[test]
    fn lang_switch_repaints_immediately_and_persists_for_the_workspace() {
        let cfg = test_cfg();
        let (_tx, _rx) = std::sync::mpsc::channel::<AppEvent>();
        let (ctl, _commands) = crate::controller::test_controller();
        let mut app = App::new(Theme::dark(), cfg.clone(), "s1".into());

        app.run_slash("lang", "zh", &ctl);

        let frame = crate::ui::dump_frame(&mut app, 100, 24);
        assert!(
            frame.replace(' ', "").contains("输入你的任何命令"),
            "{frame}"
        );

        let mut restarted = App::new(Theme::dark(), cfg, "s2".into());
        let frame = crate::ui::dump_frame(&mut restarted, 100, 24);
        assert!(
            frame.replace(' ', "").contains("输入你的任何命令"),
            "{frame}"
        );
        let current = std::path::Path::new(&restarted.cfg.home).join("settings.json");
        let saved: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&current).expect("read persisted settings"),
        )
        .unwrap();
        assert_eq!(
            saved["language"], "zh",
            "/lang persists the language for the workspace"
        );
    }

    #[test]
    fn child_session_updates_do_not_enter_the_parent_transcript() {
        let (mut app, _ctl, _rx) = test_app();
        app.apply_ui(crate::events::UiEvent::SubagentStarted {
            parent: "dsh-test".into(),
            child: "child-1".into(),
            label: None,
        });
        app.apply_ui(crate::events::UiEvent::TextDelta {
            session: "child-1".into(),
            text: "child-only output".into(),
        });

        let rendered = app
            .transcript
            .lines(&Theme::dark(), 80, '⠋')
            .iter()
            .flat_map(|line| line.spans.iter().map(|span| span.content.as_ref()))
            .collect::<String>();
        assert!(
            !rendered.contains("child-only output"),
            "child content must stay out of the parent transcript: {rendered}"
        );
    }

    #[test]
    fn a_running_subagent_keeps_the_spinner_advancing() {
        let (mut app, _ctl, _rx) = test_app();
        app.apply_ui(crate::events::UiEvent::SubagentStarted {
            parent: "dsh-test".into(),
            child: "child-1".into(),
            label: None,
        });
        let before = app.spinner_idx;

        app.tick();

        assert_ne!(app.spinner_idx, before);
    }

    #[test]
    fn down_on_an_empty_prompt_opens_the_agent_switcher() {
        let (mut app, ctl, _rx) = test_app();
        app.apply_ui(crate::events::UiEvent::SubagentStarted {
            parent: "dsh-test".into(),
            child: "child-1".into(),
            label: None,
        });

        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &ctl);

        let picker = app.picker.as_ref().expect("agent switcher opens");
        assert!(picker.title.contains("agents"));
        let ids: Vec<&str> = picker.items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["dsh-test", "child-1"]);
    }

    #[test]
    fn enter_from_the_agent_switcher_opens_the_child_transcript() {
        let (mut app, ctl, _rx) = test_app();
        app.transcript.push_user(
            "main-only text".into(),
            crate::transcript::Delivery::Delivered,
        );
        app.apply_ui(crate::events::UiEvent::SubagentStarted {
            parent: "dsh-test".into(),
            child: "child-1".into(),
            label: None,
        });
        app.apply_ui(crate::events::UiEvent::TextDelta {
            session: "child-1".into(),
            text: "child-only output".into(),
        });
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &ctl);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);

        let frame = crate::ui::dump_frame(&mut app, 100, 24);
        assert!(frame.contains("child-only output"), "{frame}");
        assert!(!frame.contains("main-only text"), "{frame}");
    }

    #[test]
    fn esc_from_a_child_transcript_returns_to_main() {
        let (mut app, ctl, _rx) = test_app();
        app.transcript.push_user(
            "main-only text".into(),
            crate::transcript::Delivery::Delivered,
        );
        app.apply_ui(crate::events::UiEvent::SubagentStarted {
            parent: "dsh-test".into(),
            child: "child-1".into(),
            label: None,
        });
        app.apply_ui(crate::events::UiEvent::TextDelta {
            session: "child-1".into(),
            text: "child-only output".into(),
        });
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &ctl);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);

        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &ctl);

        let frame = crate::ui::dump_frame(&mut app, 100, 24);
        assert!(frame.contains("main-only text"), "{frame}");
        assert!(!frame.contains("child-only output"), "{frame}");
    }

    #[test]
    fn child_transcript_view_does_not_accept_composer_input() {
        let (mut app, ctl, _rx) = test_app();
        app.apply_ui(crate::events::UiEvent::SubagentStarted {
            parent: "dsh-test".into(),
            child: "child-1".into(),
            label: None,
        });
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &ctl);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);

        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), &ctl);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);

        assert!(
            app.input.is_empty(),
            "child view must not edit the main draft"
        );
        assert!(
            app.transcript.cells.iter().all(|cell| !matches!(
                &cell.kind,
                crate::transcript::CellKind::User { text, .. } if text == "x"
            )),
            "child view must not submit a main-session prompt"
        );
    }

    /// A child view replaces the composer, so a frame without a well must
    /// clear the mouse seam: a click where the parent's well used to be can
    /// neither move the main draft's caret nor arm a drag.
    #[test]
    fn a_child_view_frame_clears_the_well_hit_target() {
        let (mut app, _ctl, _rx) = test_app();
        app.input.set("parent draft".into());
        let _ = crate::ui::dump_frame(&mut app, 100, 24);
        let well = app.composer_area;
        assert!(
            well.height > 0,
            "the parent frame records the well: {well:?}"
        );

        app.apply_ui(crate::events::UiEvent::SubagentStarted {
            parent: "dsh-test".into(),
            child: "child-1".into(),
            label: None,
        });
        // The switcher's ↓ only opens on an empty draft, so take the view the
        // way it lands it and keep the parent draft in place.
        app.active_subagent = Some("child-1".into());
        assert_eq!(app.active_subagent.as_deref(), Some("child-1"));

        let _ = crate::ui::dump_frame(&mut app, 100, 24);
        assert_eq!(app.composer_area, Rect::default(), "the well is gone");

        let caret = app.input.cursor_char();
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: well.x + 4,
            row: well.y,
            modifiers: KeyModifiers::NONE,
        });
        assert!(!app.input_selecting, "no composer drag in a child view");
        assert!(app.input_sel.is_none());
        assert_eq!(app.input.cursor_char(), caret, "the draft caret stays put");
    }

    #[test]
    fn down_from_a_child_view_preselects_the_next_agent() {
        let (mut app, ctl, _rx) = test_app();
        for child in ["child-1", "child-2"] {
            app.apply_ui(crate::events::UiEvent::SubagentStarted {
                parent: "dsh-test".into(),
                child: child.into(),
                label: None,
            });
        }
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &ctl);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);
        assert_eq!(app.active_subagent.as_deref(), Some("child-1"));

        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &ctl);

        let picker = app.picker.as_ref().expect("agent switcher reopens");
        assert_eq!(picker.items[picker.sel].id, "child-2");
    }

    #[test]
    fn q_from_a_child_transcript_returns_to_main() {
        let (mut app, ctl, _rx) = test_app();
        app.apply_ui(crate::events::UiEvent::SubagentStarted {
            parent: "dsh-test".into(),
            child: "child-1".into(),
            label: None,
        });
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &ctl);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);

        app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE), &ctl);

        assert!(app.active_subagent.is_none());
    }

    #[test]
    fn a_new_session_clears_the_previous_agent_views() {
        let (mut app, ctl, _rx) = test_app();
        app.apply_ui(crate::events::UiEvent::SubagentStarted {
            parent: "dsh-test".into(),
            child: "child-1".into(),
            label: None,
        });
        assert_eq!(app.subagents.len(), 1);

        app.run_slash("new", "fresh", &ctl);

        assert_eq!(
            app.subagents.len(),
            1,
            "keep the old view until the switch succeeds"
        );
        app.handle(
            AppEvent::Ctl(CtlEvent::SessionBound {
                session_id: "new-session".into(),
                notice: None,
                model: None,
                effort: None,
            }),
            &ctl,
        );
        assert!(app.subagents.is_empty());
        assert!(app.active_subagent.is_none());
    }

    #[test]
    fn cmd_right_moves_to_the_current_wrapped_line_end_not_the_draft_end() {
        let (mut app, ctl, _rx) = test_app();
        app.input.set("abcdefghij".into());
        app.input.set_cursor_char(6);
        app.composer_wrap_width = 4;

        app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::SUPER), &ctl);

        assert_eq!(
            app.input.cursor_char(),
            8,
            "second visual row ends after 'h'"
        );
        // The layout mirror keeps the upstream line-end affinity: the caret
        // sits at the end of the second visual row (row 1, display col 4).
        let layout = app.input.layout(4);
        let row = layout
            .rows
            .iter()
            .position(|r| r.start_char <= 8 && 8 <= r.end_char)
            .expect("cursor row in the layout mirror");
        assert_eq!(row, 1, "second visual row");
        assert_eq!(8 - layout.rows[row].start_char, 4, "display col 4");
    }

    #[test]
    fn selecting_same_model_id_from_another_provider_switches_provider() {
        let (mut app, ctl, _rx) = test_app();
        app.cfg.provider = "coding-plan-a".into();
        app.cfg.model = "deepseek-v4".into();

        app.select_model(
            PickerItem {
                id: "deepseek-v4".into(),
                label: "deepseek-v4".into(),
                meta: "coding-plan-b · DeepSeek V4".into(),
                provider: Some("coding-plan-b".into()),
            },
            &ctl,
        );

        assert_eq!(app.cfg.provider, "coding-plan-b");
        assert_eq!(app.selected_model.as_deref(), Some("deepseek-v4"));
    }

    #[test]
    fn live_acp_new_does_not_invent_a_local_id() {
        let (mut app, ctl, _rx) = test_app();
        let before = app.session_id.clone();
        app.run_slash("new", "fresh", &ctl);
        assert_eq!(app.session_id, before, "ACP /new waits for session/new");
        app.handle(
            AppEvent::Ctl(CtlEvent::SessionBound {
                session_id: "acp-9".into(),
                notice: Some("new session · acp-9".into()),
                model: None,
                effort: None,
            }),
            &ctl,
        );
        assert_eq!(app.session_id, "acp-9");
    }

    #[test]
    fn acp_session_list_opens_picker_and_prefix_loads() {
        let (mut app, ctl, _rx) = test_app();
        app.load_session = true;
        app.handle(
            AppEvent::Ctl(CtlEvent::SessionList {
                sessions: vec![
                    SessionListItem {
                        id: "s-old".into(),
                        title: Some("hello".into()),
                        updated_at: Some("yesterday".into()),
                    },
                    SessionListItem {
                        id: "s-other".into(),
                        title: None,
                        updated_at: None,
                    },
                ],
                prefix: None,
            }),
            &ctl,
        );
        let picker = app.picker.as_ref().expect("ACP resume picker");
        assert_eq!(picker.items[0].label, "hello");
        assert_eq!(picker.items[1].label, "s-other");

        app.picker = None;
        app.handle(
            AppEvent::Ctl(CtlEvent::SessionList {
                sessions: vec![SessionListItem {
                    id: "s-old".into(),
                    title: None,
                    updated_at: None,
                }],
                prefix: Some("s-old".into()),
            }),
            &ctl,
        );
        assert_ne!(app.session_id, "s-old", "listing only requests the switch");
        app.handle(
            AppEvent::Ctl(CtlEvent::SessionBound {
                session_id: "s-old".into(),
                notice: None,
                model: None,
                effort: None,
            }),
            &ctl,
        );
        assert_eq!(app.session_id, "s-old");
        assert!(app.picker.is_none());
    }

    #[test]
    fn agent_caps_gate_resume_to_session_list() {
        let (mut app, ctl, _rx) = test_app();
        app.handle(
            AppEvent::Ctl(CtlEvent::AgentCaps { load_session: true }),
            &ctl,
        );
        assert!(app.load_session);
        app.run_slash("resume", "", &ctl);
        assert!(
            app.picker.is_none(),
            "live ACP /resume waits for session/list"
        );
    }

    #[test]
    fn slash_permission_opens_picker_marking_current() {
        let (mut app, ctl, _rx) = test_app();
        app.run_slash("permission", "", &ctl);
        let picker = app.picker.as_ref().expect("permission picker opens");
        assert!(matches!(picker.kind, PickerKind::Permission));
        let ids: Vec<&str> = picker.items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["read-only", "workspace-write", "danger-full-access"]);
        assert_eq!(picker.sel, 2, "danger-full-access is the default");
        assert!(
            picker.items[2].meta.contains("default"),
            "unreported → marked default"
        );

        app.modes.permission = Some("danger-full-access".into());
        app.run_slash("permission", "", &ctl);
        let picker = app.picker.as_ref().expect("picker reopens");
        assert_eq!(picker.sel, 2, "selection lands on the reported preset");
        assert!(picker.items[2].meta.contains("current"));
    }

    /// The picker's meanings and markers follow the interface language; the
    /// preset ids never do.
    #[test]
    fn permission_picker_rows_speak_the_interface_language() {
        let (mut app, ctl, _rx) = test_app();
        app.locale = Locale::Zh;
        app.run_slash("permission", "", &ctl);
        let picker = app.picker.as_ref().expect("permission picker opens");
        assert_eq!(picker.sel, 2, "danger-full-access is the default");
        assert!(
            picker.items[0].meta.contains("只读"),
            "{}",
            picker.items[0].meta
        );
        assert!(
            picker.items[2].meta.contains("完全文件访问") && picker.items[2].meta.contains("默认"),
            "zh meaning + marker: {}",
            picker.items[2].meta
        );
        assert_eq!(
            picker
                .items
                .iter()
                .map(|i| i.id.as_str())
                .collect::<Vec<_>>(),
            ["read-only", "workspace-write", "danger-full-access"],
            "ids stay the ids /permission takes"
        );
        assert_eq!(
            permission_desc(Locale::Zh, "danger-full-access"),
            Some("完全文件访问 · 关闭审批 —— 仅限信任目录")
        );
        assert_eq!(
            permission_desc(Locale::En, "read-only"),
            Some("read only — no file writes")
        );
        // A preset outside the stock table carries no invented meaning.
        assert_eq!(permission_desc(Locale::Zh, "custom-preset"), None);

        app.modes.permission = Some("read-only".into());
        app.run_slash("permission", "", &ctl);
        let picker = app.picker.as_ref().expect("picker reopens");
        assert!(
            picker.items[0].meta.contains("当前"),
            "{}",
            picker.items[0].meta
        );
    }

    /// The slash menu's argument hints are chrome, so they translate too.
    #[test]
    fn slash_argument_hints_follow_the_interface_language() {
        let (mut app, _ctl, _rx) = test_app();
        app.input.set("/effort ".into());
        let en: Vec<String> = app.slash_matches().into_iter().map(|e| e.desc).collect();
        assert!(en[0].contains("disable extended reasoning"), "{en:?}");

        app.locale = Locale::Zh;
        app.input.set("/effort ".into());
        let zh: Vec<String> = app.slash_matches().into_iter().map(|e| e.desc).collect();
        assert_eq!(
            zh,
            ["关闭扩展推理", "低推理强度", "高推理强度", "最高推理强度"]
        );

        app.input.set("/theme ".into());
        let zh: Vec<String> = app.slash_matches().into_iter().map(|e| e.desc).collect();
        assert_eq!(zh[0], "深色外观");
        assert_eq!(zh[1], "浅色外观");
        assert!(zh[2..].iter().all(|desc| desc == "主题包"), "{zh:?}");
    }

    #[test]
    fn permission_aliases_normalize() {
        assert_eq!(normalize_permission("full"), Some("danger-full-access"));
        assert_eq!(normalize_permission("YOLO"), Some("danger-full-access"));
        assert_eq!(normalize_permission(" ws "), Some("workspace-write"));
        assert_eq!(normalize_permission("read-only"), Some("read-only"));
        assert_eq!(normalize_permission("RO"), Some("read-only"));
        assert_eq!(permission_label("read-only"), "Read Only");
        assert_eq!(permission_label("workspace-write"), "Workspace Write");
        assert_eq!(permission_label("danger-full-access"), "Full access");
    }

    #[test]
    fn image_media_type_maps_extensions() {
        assert_eq!(media_type_for("a.png"), Some("image/png"));
        assert_eq!(media_type_for("a.JPEG"), Some("image/jpeg"));
        assert_eq!(media_type_for("/tmp/x.webp"), Some("image/webp"));
        assert_eq!(media_type_for("x.gif"), Some("image/gif"));
        assert_eq!(media_type_for("notes.txt"), None);
    }

    #[test]
    fn slash_permission_alias_round_trips_the_durable_event() {
        let (mut app, ctl, _rx) = test_app();
        app.run_slash("permission", "full", &ctl);
        // The driver echoes the permission facts; folding them flips the chip.
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::PermissionPreset {
                session: app.session_id.clone(),
                preset: "danger-full-access".into(),
            }),
            &ctl,
        );
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::ApprovalPolicy {
                session: app.session_id.clone(),
                policy: "never".into(),
            }),
            &ctl,
        );
        assert_eq!(app.modes.permission.as_deref(), Some("danger-full-access"));
        assert_eq!(app.modes.approval.as_deref(), Some("never"));
    }

    #[test]
    fn shift_tab_cycles_between_the_stock_presets() {
        let (mut app, ctl, _rx) = test_app();
        assert_eq!(
            app.current_permission(),
            "danger-full-access",
            "assumed default"
        );

        // shift+tab sends the preset; the ack event folds the mode and spends
        // the request that asked for it.
        for expected in ["read-only", "workspace-write", "danger-full-access"] {
            app.cycle_permission(&ctl);
            assert_eq!(
                app.pending_permission.as_deref(),
                Some(expected),
                "asked for"
            );
            app.handle(permission_echo(&app, expected), &ctl);
            assert_eq!(app.current_permission(), expected);
            assert!(
                app.pending_permission.is_none(),
                "the matching echo spends the request"
            );
        }
    }

    /// A turn holds the driver's command channel to its end (`DriverHandle`:
    /// turns serialize inside the driver), so a chord taken mid-turn waits for
    /// the boundary. Two things follow. The press has to say it is waiting,
    /// because the chip cannot move until the echo lands; and the next press has
    /// to step from the preset that was *asked* for — measuring from the chip
    /// would name the same target twice, and the driver drops a repeat as a
    /// no-op, so the cycle would stall exactly while the reader is pressing it.
    #[test]
    fn a_mid_turn_switch_waits_and_the_next_press_steps_from_the_request() {
        let (ctl, commands) = crate::controller::test_controller();
        let mut app = App::new(Theme::dark(), test_cfg(), "dsh-test".into());
        app.locale = crate::locale::Locale::En;
        app.modes.permission = Some("workspace-write".into());
        app.state = RunState::Running;

        app.cycle_permission(&ctl);
        assert_eq!(next_permission_switch(&commands), "danger-full-access");
        assert_eq!(
            app.tip.as_ref().map(|(text, _)| text.as_str()),
            Some("permission → Full access · applies after this turn"),
            "a waiting switch names itself and its reason"
        );

        app.cycle_permission(&ctl);
        assert_eq!(
            next_permission_switch(&commands),
            "read-only",
            "one step per press, not the same ask twice"
        );

        // The driver applies queued switches in order and echoes each one, so a
        // newer request survives the echo of the older one.
        app.handle(permission_echo(&app, "danger-full-access"), &ctl);
        assert_eq!(
            app.pending_permission.as_deref(),
            Some("read-only"),
            "an older echo must not spend a newer request"
        );
        app.handle(permission_echo(&app, "read-only"), &ctl);
        assert!(app.pending_permission.is_none());
        assert_eq!(app.current_permission(), "read-only");
    }

    /// The tick that lands the waiting switch: `/permission` names an absolute
    /// preset, so it can name the one already on its way. Asking again would
    /// buy a second rebuild of the local tools at the turn boundary, and a
    /// preset the host already reports needs no request at all.
    #[test]
    fn asking_twice_for_the_same_preset_asks_the_host_once() {
        let (ctl, commands) = crate::controller::test_controller();
        let mut app = App::new(Theme::dark(), test_cfg(), "dsh-test".into());
        app.locale = crate::locale::Locale::En;
        app.modes.permission = Some("workspace-write".into());
        app.state = RunState::Running;

        app.set_permission("read-only".into(), &ctl);
        assert_eq!(next_permission_switch(&commands), "read-only");
        app.set_permission("read-only".into(), &ctl);
        assert!(
            commands.try_recv().is_err(),
            "a repeat of the request in flight is a no-op"
        );
        assert_eq!(
            app.tip.as_ref().map(|(text, _)| text.as_str()),
            Some("permission → Read Only · applies after this turn"),
            "the waiting line still stands"
        );

        // Once the host reports it, the same ask is just the current preset.
        app.handle(permission_echo(&app, "read-only"), &ctl);
        app.set_permission("read-only".into(), &ctl);
        assert!(commands.try_recv().is_err());
        assert_eq!(
            app.tip.as_ref().map(|(text, _)| text.as_str()),
            Some("permission already Read Only")
        );
    }

    /// A switch the host can answer right away keeps the tip row quiet: the
    /// durable echo folding the chip is the whole confirmation, and a bound
    /// idle session gets that echo before a tip could be read.
    #[test]
    fn a_bound_idle_switch_leaves_the_tip_row_alone() {
        let (mut app, ctl, _rx) = test_app();
        app.modes.permission = Some("workspace-write".into());
        app.cycle_permission(&ctl);
        assert!(app.tip.is_none(), "no waiting line when nothing waits");
    }

    fn permission_echo(app: &App, preset: &str) -> AppEvent {
        AppEvent::Ui(crate::events::UiEvent::PermissionPreset {
            session: app.session_id.clone(),
            preset: preset.into(),
        })
    }

    fn next_permission_switch(commands: &Receiver<Cmd>) -> String {
        match commands.try_recv() {
            Ok(Cmd::SetPermission { preset, .. }) => preset,
            other => panic!("expected a permission switch, got {other:?}"),
        }
    }

    #[test]
    fn permission_facts_fold_the_chip_without_touching_the_timeline() {
        let (mut app, ctl, _rx) = test_app();
        let cells_before = app.transcript.cells.len();
        for ui in [
            crate::events::UiEvent::SandboxMode {
                session: app.session_id.clone(),
                mode: "read-only".into(),
            },
            crate::events::UiEvent::ApprovalPolicy {
                session: app.session_id.clone(),
                policy: "ask".into(),
            },
            crate::events::UiEvent::PermissionPreset {
                session: app.session_id.clone(),
                preset: "read-only".into(),
            },
        ] {
            app.handle(AppEvent::Ui(ui), &ctl);
        }
        assert_eq!(app.modes.sandbox.as_deref(), Some("read-only"));
        assert_eq!(app.modes.approval.as_deref(), Some("ask"));
        assert_eq!(app.modes.permission.as_deref(), Some("read-only"));
        assert_eq!(
            app.transcript.cells.len(),
            cells_before,
            "a switch is confirmed by the meta row's chips, not by timeline lines"
        );
    }

    #[test]
    fn a_switch_borrows_the_tip_only_while_the_chips_are_hidden() {
        let (mut app, ctl, _rx) = test_app();
        // A bound session shows the permission chip, so the switch is silent.
        app.set_permission("read-only".into(), &ctl);
        assert!(app.tip.is_none());
        // A keyless boot has no session to chip: the staged switch keeps the
        // tip line, which is the only place left to say it.
        app.session_bound = false;
        app.set_permission("workspace-write".into(), &ctl);
        assert!(app.tip.is_some());
    }

    #[test]
    fn staged_images_live_as_inline_tokens_and_esc_clears_them() {
        let (mut app, ctl, _rx) = test_app();
        assert!(app.pending_images.is_empty());
        app.stage_image(
            "clipboard.png".into(),
            "clipboard".into(),
            "image/png".into(),
            vec![0u8; 8],
            String::new(),
        );
        app.stage_image(
            "shot-2.png".into(),
            "clipboard".into(),
            "image/png".into(),
            vec![1u8; 8],
            String::new(),
        );
        assert_eq!(
            app.pending_images.len(),
            2,
            "images stage instead of sending"
        );
        assert!(app.input.buf().contains("[image 1]") && app.input.buf().contains("[image 2]"));
        app.handle_esc(&ctl);
        assert!(app.input.is_empty(), "esc clears the draft");
        assert!(app.pending_images.is_empty(), "chips go with the draft");
    }

    /// Staging an image opens its preview on its own — `/clip`, ctrl+v and an
    /// `@…png` path all funnel through `stage_image` — and the card stays
    /// while the caption is typed, then leaves with the image.
    #[test]
    fn a_fresh_stage_pins_its_preview_until_the_image_leaves_the_draft() {
        let (mut app, _ctl, _rx) = test_app();
        app.stage_image(
            "clipboard.png".into(),
            "clipboard".into(),
            "image/png".into(),
            png_header(64, 64),
            String::new(),
        );
        assert_eq!(
            app.preview_att(),
            Some(0),
            "the fresh stage previews itself"
        );

        // The caption moves the text cursor off the chip: the pin holds.
        app.input.insert_str(" a caption");
        assert_eq!(app.preview_att(), Some(0), "the pin outlives the caption");

        // Hovering a chip still wins over the pin.
        app.hover_att = None;
        app.stage_image(
            "shot-2.png".into(),
            "clipboard".into(),
            "image/png".into(),
            png_header(32, 32),
            String::new(),
        );
        app.hover_att = Some(0);
        assert_eq!(app.preview_att(), Some(0), "hover picks the chip it is on");
        app.hover_att = None;

        // The card is really on screen, and it is the *staged* image's.
        let frame = crate::ui::dump_frame(&mut app, 100, 30);
        assert!(
            frame.contains("32×32 px"),
            "the pinned image's dims: {frame}"
        );
        assert!(
            frame.contains("removes the image"),
            "the card is up: {frame}"
        );

        // Deleting the pinned chip takes the card with it, and the next
        // staged image pins itself instead.
        app.preview_pin = Some(app.pending_images.get(1).unwrap().id);
        app.input.clear();
        app.reconcile_attachments();
        assert!(app.pending_images.is_empty(), "the draft took the chips");
        assert_eq!(app.preview_att(), None, "no image, no card");
        assert_eq!(app.preview_pin, None, "a pin dies with its image");
    }

    /// A bag of bytes that reads as a PNG of the given pixel size.
    fn png_header(w: u32, h: u32) -> Vec<u8> {
        let mut png = vec![0u8; 32];
        png[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        png[16..20].copy_from_slice(&w.to_be_bytes());
        png[20..24].copy_from_slice(&h.to_be_bytes());
        png
    }

    /// `/image @pics/a.png` is the path the `@` browser hands over: the
    /// marker is grammar, and the rest resolves against the workspace (the
    /// root the browser listed) instead of the process cwd.
    #[test]
    fn slash_image_takes_the_mention_path_the_browser_inserts() {
        let workspace = fresh_root();
        std::fs::create_dir_all(format!("{workspace}/pics")).unwrap();
        std::fs::write(format!("{workspace}/pics/a.png"), png_header(8, 8)).unwrap();
        let (mut app, ctl, _rx) = test_app();
        app.cfg.workspace = workspace.clone();

        app.run_slash("image", "@pics/a.png a caption", &ctl);
        // The loader reads off-thread; poll the way the event loop does.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while app.pending_images.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
            app.poll_attachments();
        }
        assert_eq!(app.pending_images.len(), 1, "the mention path stages");
        let image = app.pending_images.get(0).unwrap();
        assert_eq!(image.name, "a.png");
        assert!(
            image.path.ends_with("/pics/a.png"),
            "stored as the resolved file: {}",
            image.path
        );
        assert_eq!(app.input.buf().trim(), "a caption [image 1]");
    }

    #[test]
    fn backspace_on_a_chip_cuts_the_whole_token() {
        let (mut app, ctl, _rx) = test_app();
        app.stage_image(
            "a.png".into(),
            "p".into(),
            "image/png".into(),
            vec![0u8; 4],
            String::new(),
        );
        app.stage_image(
            "b.png".into(),
            "p".into(),
            "image/png".into(),
            vec![1u8; 4],
            String::new(),
        );
        // Cursor sits right after "[image 2]" — one backspace eats the
        // whole token and un-stages that image only.
        app.handle_key(
            crossterm::event::KeyEvent::new(
                KeyCode::Backspace,
                crossterm::event::KeyModifiers::NONE,
            ),
            &ctl,
        );
        assert_eq!(
            app.pending_images.len(),
            1,
            "backspace pops the chip under the cursor"
        );
        assert_eq!(app.pending_images.get(0).unwrap().name, "a.png");
        assert!(app.input.buf().contains("[image 1]"));
        assert!(!app.input.buf().contains("[image 2]"));
    }

    #[test]
    fn editing_a_token_away_unstages_its_image() {
        let (mut app, ctl, _rx) = test_app();
        app.stage_image(
            "a.png".into(),
            "p".into(),
            "image/png".into(),
            vec![0u8; 4],
            String::new(),
        );
        // Simulate a kill that leaves a broken token, then any key event.
        app.input.set("[image 1".into());
        app.handle_key(
            crossterm::event::KeyEvent::new(
                KeyCode::Char('x'),
                crossterm::event::KeyModifiers::NONE,
            ),
            &ctl,
        );
        assert!(
            app.pending_images.is_empty(),
            "broken token reconciles the tray"
        );
    }

    #[test]
    fn esc_clears_draft_when_idle() {
        let (mut app, ctl, _rx) = test_app();
        app.input.set("hello".into());
        app.handle_esc(&ctl);
        assert!(app.input.is_empty(), "single esc clears the draft");
    }

    #[test]
    fn cancel_requested_stops_in_flight_tools() {
        let (mut app, ctl, _rx) = test_app();
        app.state = RunState::Running;
        app.transcript.apply(crate::events::UiEvent::ToolCall {
            session: app.session_id.clone(),
            call_id: "c1".into(),
            name: "bash".into(),
            arguments: r#"{"command":"grep"}"#.into(),
        });
        app.handle(AppEvent::Ctl(CtlEvent::CancelRequested), &ctl);
        assert_eq!(app.state_note, "cancelling");
        assert!(
            matches!(app.state, RunState::Running),
            "prompt has not unwound yet"
        );
        match &app.transcript.cells.last().unwrap().kind {
            crate::transcript::CellKind::Tool { ok, error, .. } => {
                assert_eq!(*ok, Some(false));
                assert_eq!(error.as_deref(), Some("cancelled"));
            }
            other => panic!("expected tool, got {other:?}"),
        }
    }

    #[test]
    fn send_now_while_running_is_a_steer_not_a_cancelled_queue_item() {
        let (mut app, ctl, _rx) = test_app();
        app.state = RunState::Running;
        app.input.set("change course".into());

        app.send_now(&ctl);

        assert!(matches!(app.state, RunState::Running));
        assert_eq!(app.queued, 0);
        assert_ne!(app.state_note, "cancelling");
        assert!(matches!(
            app.transcript.cells.last().map(|cell| &cell.kind),
            Some(crate::transcript::CellKind::User {
                text,
                // Pending steering until the agent admits it at a boundary.
                delivery: crate::transcript::Delivery::Steering,
            })
                if text == "change course"
        ));
    }

    #[test]
    fn rejected_send_now_becomes_visible_fifo_without_stopping_the_active_turn() {
        let (mut app, ctl, _rx) = test_app();
        app.state = RunState::Running;
        app.input.set("change course".into());

        app.send_now(&ctl);
        let message_id = *app
            .queue
            .steering
            .keys()
            .next()
            .expect("tracked steer command");
        app.handle(
            AppEvent::Ctl(CtlEvent::SteerSettled {
                message_id,
                deferred: true,
            }),
            &ctl,
        );

        assert!(matches!(app.state, RunState::Running));
        assert_eq!(app.queued, 1);
        assert!(matches!(
            app.transcript.cells.last().map(|cell| &cell.kind),
            Some(crate::transcript::CellKind::User {
                text,
                delivery: crate::transcript::Delivery::Queued,
            }) if text == "change course"
        ));
    }

    /// The handoff ack preserves the pending tint until a committed receipt.
    #[test]
    fn a_committed_queue_head_steer_clears_the_pending_tint() {
        let (mut app, ctl, _rx) = test_app();
        app.state = RunState::Running;
        app.send_agent_text("head".into(), &ctl);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);
        let (message_id, cells) = {
            let (id, pending) = app.queue.steering.iter().next().expect("steer");
            (*id, pending.cells.clone())
        };
        app.handle(
            AppEvent::Ctl(CtlEvent::SteerSettled {
                message_id,
                deferred: false,
            }),
            &ctl,
        );
        assert!(app.queue.steering.contains_key(&message_id));
        assert!(matches!(
            app.transcript.cells[cells[0]].kind,
            crate::transcript::CellKind::User {
                delivery: crate::transcript::Delivery::Steering,
                ..
            }
        ));
        app.handle(
            AppEvent::Ctl(CtlEvent::SteerAdmitted {
                message_ids: vec![message_id],
            }),
            &ctl,
        );
        assert!(app.queue.steering.is_empty());
        for cell in cells {
            assert!(matches!(
                &app.transcript.cells[cell].kind,
                crate::transcript::CellKind::User {
                    delivery: crate::transcript::Delivery::Delivered,
                    ..
                }
            ));
        }
    }

    #[test]
    fn send_now_with_an_image_keeps_the_active_turn_running() {
        let (mut app, ctl, _rx) = test_app();
        app.state = RunState::Running;
        app.stage_image(
            "shot.png".into(),
            "clipboard".into(),
            "image/png".into(),
            vec![1, 2, 3],
            String::new(),
        );

        app.send_now(&ctl);

        assert!(matches!(app.state, RunState::Running));
        assert_eq!(app.queued, 0);
        assert!(matches!(
            app.transcript.cells.last().map(|cell| &cell.kind),
            Some(crate::transcript::CellKind::Image {
                delivery: crate::transcript::Delivery::Steering,
                ..
            })
        ));
    }

    /// The busy-Enter preference is harness's `busyEnter`: plain Enter takes
    /// the selected mode, the accelerated chord the other one, an idle session
    /// sends either way, and a built-in `/` command line is never queued or
    /// steered.
    #[test]
    fn the_busy_enter_setting_swaps_what_enter_and_the_chord_do() {
        let (mut app, _ctl, _rx) = test_app();
        app.state = RunState::Running;
        assert_eq!(
            app.submit_mode(false),
            SubmitMode::Queue,
            "default is Queue"
        );
        assert_eq!(app.submit_mode(true), SubmitMode::Steer);

        app.enter = crate::locale::EnterBehavior::Steer;
        assert_eq!(app.submit_mode(false), SubmitMode::Steer);
        assert_eq!(app.submit_mode(true), SubmitMode::Queue, "the chord flips");

        // Idle: both gestures open a fresh turn (harness resolves them to the
        // same Queue-mode send).
        app.state = RunState::Idle;
        assert_eq!(app.submit_mode(false), SubmitMode::Send);
        assert_eq!(app.submit_mode(true), SubmitMode::Send);

        // A built-in command runs immediately under either gesture.
        app.state = RunState::Running;
        app.input.set("/model".into());
        assert_eq!(app.submit_mode(false), SubmitMode::Send);
        assert_eq!(app.submit_mode(true), SubmitMode::Send);

        // A skill line ships as a prompt, so it follows the Enter pair.
        app.input.set("/shipit now".into());
        assert_eq!(app.submit_mode(false), SubmitMode::Steer);
        assert_eq!(app.submit_mode(true), SubmitMode::Queue);
    }

    /// The chord steers without touching the interrupt channel, and with the
    /// preference set to steer the same key queues instead.
    #[test]
    fn the_accelerated_chord_steers_while_enter_queues() {
        let (mut app, _demo, _rx) = test_app();
        let (ctl, commands) = crate::controller::test_controller();
        app.state = RunState::Running;
        app.input.set("change course".into());

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL), &ctl);

        assert!(
            matches!(commands.try_recv(), Ok(Cmd::Steer { text, .. }) if text == "change course"),
            "ctrl+enter hands the text to the running turn"
        );
        assert!(
            commands.try_recv().is_err(),
            "no interrupt is sent: a steer is not a cancel"
        );

        // With the preference flipped the same key queues client-side.
        app.enter = crate::locale::EnterBehavior::Steer;
        app.input.set("later".into());
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL), &ctl);
        assert_eq!(app.queued, 1);
        assert_eq!(app.queue.rows.len(), 1);
        assert!(
            matches!(commands.try_recv(), Ok(Cmd::Queue { item_id, text, .. })
                if text == "later" && item_id == app.queue.rows[0].id),
            "queueing is the host's job now: the row rides Cmd::Queue"
        );

        // Plain Enter now steers, since it takes the selected mode.
        app.input.set("now instead".into());
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);
        assert!(
            matches!(commands.try_recv(), Ok(Cmd::Steer { text, .. }) if text == "now instead")
        );
    }

    /// Empty draft + chord: every queued follow-up goes into the running turn,
    /// in FIFO order (harness's empty-draft steer-all gesture).
    #[test]
    fn an_empty_draft_chord_steers_every_queued_follow_up_in_order() {
        let (mut app, _demo, _rx) = test_app();
        let (ctl, commands) = crate::controller::test_controller();
        app.state = RunState::Running;
        app.send_agent_text("first".into(), &ctl);
        app.send_agent_text("second".into(), &ctl);
        assert_eq!(app.queued, 2, "two rows in the composer's view");
        let queued: Vec<String> = std::iter::from_fn(|| commands.try_recv().ok())
            .filter_map(|cmd| match cmd {
                Cmd::Queue { text, .. } => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(queued, ["first", "second"], "the host was told about both");

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL), &ctl);

        let steered: Vec<String> = std::iter::from_fn(|| commands.try_recv().ok())
            .filter_map(|cmd| match cmd {
                Cmd::Steer { text, .. } => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(steered, ["first", "second"], "FIFO, all of them");
        assert_eq!(app.queued, 0, "the queue emptied into the turn");
        assert_eq!(
            app.queue.steering.len(),
            2,
            "both echoes await their settlement"
        );
    }

    /// The pending-steering row becomes an ordinary user row the moment the
    /// agent takes it — and a steer that never gets admitted keeps its marker.
    #[test]
    fn an_admitted_steer_stops_looking_pending() {
        let (mut app, _demo, _rx) = test_app();
        let (ctl, _commands) = crate::controller::test_controller();
        app.state = RunState::Running;
        app.input.set("change course".into());
        app.send_now(&ctl);
        let message_id = *app.queue.steering.keys().next().expect("tracked steer");
        let cell = app.transcript.cells.len() - 1;
        assert!(matches!(
            &app.transcript.cells[cell].kind,
            crate::transcript::CellKind::User {
                delivery: crate::transcript::Delivery::Steering,
                ..
            }
        ));

        app.handle(
            AppEvent::Ctl(CtlEvent::SteerAdmitted {
                message_ids: vec![message_id],
            }),
            &ctl,
        );

        assert!(app.queue.steering.is_empty(), "nothing left pending");
        assert!(matches!(
            &app.transcript.cells[cell].kind,
            crate::transcript::CellKind::User {
                delivery: crate::transcript::Delivery::Delivered,
                ..
            }
        ));
        // An unrelated id in the same report changes nothing.
        app.input.set("later".into());
        app.send_now(&ctl);
        let other = *app.queue.steering.keys().next().expect("second steer");
        app.handle(
            AppEvent::Ctl(CtlEvent::SteerAdmitted {
                message_ids: vec![message_id, 999],
            }),
            &ctl,
        );
        assert!(
            app.queue.steering.contains_key(&other),
            "a stale settlement must not clear a live steer"
        );
    }

    /// Only a steer's own rejection puts it back in the queue; a delivery
    /// settles it in place.
    #[test]
    fn a_deferred_steer_returns_to_the_queue_tail() {
        let (mut app, _demo, _rx) = test_app();
        let (ctl, _commands) = crate::controller::test_controller();
        app.state = RunState::Running;
        app.input.set("first".into());
        app.send_now(&ctl);
        app.input.set("second".into());
        app.send_now(&ctl);
        let (first, second) = {
            let mut ids: Vec<u64> = app.queue.steering.keys().copied().collect();
            ids.sort_unstable();
            (ids[0], ids[1])
        };

        app.handle(
            AppEvent::Ctl(CtlEvent::SteerSettled {
                message_id: second,
                deferred: true,
            }),
            &ctl,
        );
        app.handle(
            AppEvent::Ctl(CtlEvent::SteerSettled {
                message_id: first,
                deferred: true,
            }),
            &ctl,
        );

        assert!(app.queue.steering.is_empty());
        assert_eq!(app.queued, 2);
        let texts: Vec<String> = app
            .queue
            .rows
            .iter()
            .map(|prompt| match prompt.blocks.first() {
                Some(StagedBlock::Text(text)) => text.clone(),
                _ => String::new(),
            })
            .collect();
        assert_eq!(
            texts,
            ["second", "first"],
            "settlement order is the driver's"
        );
        for cell in &app.transcript.cells {
            if let crate::transcript::CellKind::User { text, delivery } = &cell.kind {
                assert_eq!(
                    *delivery,
                    crate::transcript::Delivery::Queued,
                    "{text} must look queued again"
                );
            }
        }
    }

    /// `ctrl+enter` on the queue list steers the highlighted row and keeps the
    /// list open on the row that took its place — the per-row counterpart of
    /// the empty-draft chord (harness's QueueDock Steer button).
    #[test]
    fn the_queue_list_steers_the_highlighted_row() {
        let (mut app, _demo, _rx) = test_app();
        let (ctl, commands) = crate::controller::test_controller();
        app.state = RunState::Running;
        app.send_agent_text("first".into(), &ctl);
        app.send_agent_text("second".into(), &ctl);
        app.send_agent_text("third".into(), &ctl);
        app.open_queue_selector();
        assert!(app.picker.is_some(), "three rows open the list");

        // Walk to the middle row and steer it with the composer's chord.
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &ctl);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL), &ctl);

        let steered: Vec<String> = std::iter::from_fn(|| commands.try_recv().ok())
            .filter_map(|cmd| match cmd {
                Cmd::Steer { text, .. } => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(steered, ["second"], "only the highlighted row went");
        assert_eq!(app.queued, 2, "the other two keep their FIFO slots");
        let remaining: Vec<String> = app
            .queue
            .rows
            .iter()
            .map(|prompt| match prompt.blocks.first() {
                Some(StagedBlock::Text(text)) => text.clone(),
                _ => String::new(),
            })
            .collect();
        assert_eq!(remaining, ["first", "third"]);
        let picker = app.picker.as_ref().expect("the list stays open");
        assert_eq!(picker.items.len(), 2, "the steered row left the list");
        assert_eq!(picker.sel, 1, "the highlight followed the row count");
        assert_eq!(picker.items[1].label, "third");
        assert!(
            picker.title.contains("ctrl+enter"),
            "the title names the key: {}",
            picker.title
        );

        // The highlight sits on the row that took the steered one's place, so
        // the next chord steers that one; the last steer closes the list.
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL), &ctl);
        assert_eq!(app.queued, 1);
        let picker = app.picker.as_ref().expect("one row left");
        assert_eq!(picker.items.len(), 1);
        assert_eq!(picker.items[picker.sel].label, "first");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL), &ctl);
        assert_eq!(app.queued, 0);
        assert!(app.picker.is_none(), "nothing queued, nothing to list");

        let steered: Vec<String> = std::iter::from_fn(|| commands.try_recv().ok())
            .filter_map(|cmd| match cmd {
                Cmd::Steer { text, .. } => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(steered, ["third", "first"], "the survivors, in list order");
    }

    /// Steering a row with no turn running still rides the steer channel: the
    /// host admits it as the next turn, and the row leaves the FIFO on the way.
    #[test]
    fn a_row_steer_with_nothing_running_rides_the_steer_channel() {
        let (mut app, _demo, _rx) = test_app();
        let (ctl, commands) = crate::controller::test_controller();
        app.state = RunState::Running;
        app.send_agent_text("first".into(), &ctl);
        app.send_agent_text("second".into(), &ctl);
        app.handle(AppEvent::Ctl(CtlEvent::Interrupted), &ctl);
        app.state = RunState::Idle;
        let _ = commands.try_recv();
        let _ = commands.try_recv();

        app.steer_queued(1, &ctl);

        assert_eq!(app.queued, 1, "the row left the client's view");
        assert!(
            matches!(commands.try_recv(), Ok(Cmd::Steer { text, .. }) if text == "second"),
            "the host decides what a steer means when nothing is running"
        );
        assert_eq!(app.queue.steering.len(), 1, "and it awaits the verdict");
    }

    /// `/enter` is gone as a builtin: its menu row with it, and a hand-typed
    /// line resolves through the skill/prompt path. The persisted busy-Enter
    /// preference still decides what plain Enter does.
    #[test]
    fn the_enter_line_ships_without_the_builtin_command() {
        let (mut app, ctl, _rx) = test_app();
        app.skills = vec![crate::bus::SkillInfo {
            name: "enter".into(),
            description: "queue or steer".into(),
            input_hint: None,
            source: None,
        }];
        assert_eq!(app.enter, crate::locale::EnterBehavior::Queue);
        assert!(
            !SLASH_COMMANDS.iter().any(|c| c.name == "enter"),
            "the command is gone"
        );
        app.input.set("/enter steer".into());
        assert!(app.slash_matches().is_empty(), "so is its menu row");

        app.submit(&ctl);

        assert!(matches!(app.state, RunState::Starting));
        assert!(matches!(
            &app.transcript.cells[0].kind,
            crate::transcript::CellKind::User { text, .. } if text == "/enter steer"
        ));

        // The preference is read back from settings.json, so a stored choice
        // outlives the command and a restart.
        app.enter = crate::locale::EnterBehavior::Steer;
        app.save_settings();
        assert_eq!(
            crate::locale::UiSettings::load(&app.cfg.home)
                .enter
                .as_deref(),
            Some("steer")
        );
        let restarted = App::new(crate::theme::Theme::dark(), app.cfg.clone(), "next".into());
        assert_eq!(restarted.enter, crate::locale::EnterBehavior::Steer);
    }

    /// `/help` names the live gesture pair, not a fixed default: the persisted
    /// preference decides which word lands on each key.
    #[test]
    fn the_help_lines_follow_the_enter_preference() {
        let (mut app, ctl, _rx) = test_app();
        app.locale = crate::locale::Locale::Zh;
        app.enter = crate::locale::EnterBehavior::Steer;

        app.run_slash("help", "", &ctl);

        let overlay = app.view_overlay.as_ref().expect("/help opens");
        let crate::slots::TuiNode::Markdown { text, .. } = &overlay.nodes[0] else {
            panic!("the help body is markdown");
        };
        assert!(
            !text.contains("{enter}") && !text.contains("{chord}"),
            "no unexpanded placeholder: {text}"
        );
        assert!(text.contains("运行中插话"), "{text}");
        assert!(text.contains("与 enter 相反：排队"), "{text}");
    }

    /// The composer hint names the pair the preference actually installed.
    #[test]
    fn the_composer_hints_follow_the_enter_setting() {
        let (mut app, _ctl, _rx) = test_app();
        app.state = RunState::Running;
        app.input.set("next step".into());
        let default_hints: String = crate::ui::context_hints(&app)
            .iter()
            .map(|span| span.content.to_string())
            .collect();
        assert!(default_hints.contains("queue"), "{default_hints}");
        assert!(default_hints.contains("steer"), "{default_hints}");

        app.enter = crate::locale::EnterBehavior::Steer;
        let flipped: String = crate::ui::context_hints(&app)
            .iter()
            .map(|span| span.content.to_string())
            .collect();
        assert!(flipped.contains("steer"), "{flipped}");
        assert!(flipped.contains("queue"), "{flipped}");
    }

    #[test]
    fn first_prompt_after_agent_ready_is_not_marked_queued() {
        let (mut app, ctl, _rx) = test_app();
        app.handle(
            AppEvent::Ctl(CtlEvent::Starting {
                runtime: "dsh-acp".into(),
            }),
            &ctl,
        );
        app.handle(
            AppEvent::Ctl(CtlEvent::Ready {
                server: "dsh-acp".into(),
            }),
            &ctl,
        );

        app.send_agent_text("first".into(), &ctl);

        assert_eq!(app.queued, 0);
        assert!(matches!(
            app.transcript.cells.last().map(|cell| &cell.kind),
            Some(crate::transcript::CellKind::User {
                delivery: crate::transcript::Delivery::Delivered,
                ..
            })
        ));
    }

    #[test]
    fn startup_lifecycle_updates_state_without_adding_transcript_rows() {
        let (mut app, ctl, _rx) = test_app();
        let cells_before = app.transcript.cells.len();

        app.handle(
            AppEvent::Ctl(CtlEvent::Starting {
                runtime: "/usr/local/bin/dsh-acp".into(),
            }),
            &ctl,
        );
        assert!(matches!(app.state, RunState::Starting));
        assert_eq!(app.transcript.cells.len(), cells_before);

        app.handle(
            AppEvent::Ctl(CtlEvent::Ready {
                server: "dsh-acp".into(),
            }),
            &ctl,
        );
        assert!(matches!(app.state, RunState::Idle));
        assert_eq!(app.server_info.as_deref(), Some("dsh-acp"));
        assert_eq!(app.transcript.cells.len(), cells_before);
    }

    #[test]
    fn first_prompt_during_runtime_start_is_active_and_only_the_second_queues() {
        let (mut app, ctl, _rx) = test_app();
        app.handle(
            AppEvent::Ctl(CtlEvent::Starting {
                runtime: "dsh-acp".into(),
            }),
            &ctl,
        );

        app.send_agent_text("first".into(), &ctl);
        app.send_agent_text("second".into(), &ctl);

        assert_eq!(app.queued, 1);
        let users = app
            .transcript
            .cells
            .iter()
            .filter_map(|cell| match &cell.kind {
                crate::transcript::CellKind::User { text, delivery } => {
                    Some((text.as_str(), *delivery))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            users,
            [
                ("first", crate::transcript::Delivery::Delivered),
                ("second", crate::transcript::Delivery::Queued)
            ]
        );
    }

    #[test]
    fn terminal_lifecycle_events_release_a_pending_first_prompt() {
        let events = vec![
            AppEvent::RuntimeExited(None),
            AppEvent::Ctl(CtlEvent::Error("failed".into())),
            AppEvent::Ctl(CtlEvent::Interrupted),
            AppEvent::Ui(crate::events::UiEvent::SessionStatus {
                session: "dsh-test".into(),
                running: false,
            }),
        ];

        for event in events {
            let (mut app, ctl, _rx) = test_app();
            app.send_agent_text("first".into(), &ctl);
            app.handle(event, &ctl);
            app.send_agent_text("retry".into(), &ctl);

            assert_eq!(app.queued, 0);
            assert!(matches!(
                app.transcript.cells.last().map(|cell| &cell.kind),
                Some(crate::transcript::CellKind::User {
                    text,
                    delivery: crate::transcript::Delivery::Delivered,
                }) if text == "retry"
            ));
        }
    }

    #[test]
    fn bracketed_paste_wrapped_csi_u_ctrl_c_still_quits() {
        let (mut app, ctl, _rx) = test_app();

        for _ in 0..2 {
            app.handle(
                AppEvent::Term(Event::Paste("\u{1b}[99;5u".to_string())),
                &ctl,
            );
        }

        assert!(app.quit, "two Ctrl+C presses should quit from idle");
        assert!(
            app.input.is_empty(),
            "the CSI-u bytes must never enter the composer"
        );
    }

    #[test]
    fn ordinary_and_mixed_paste_payloads_are_not_treated_as_keys() {
        let (mut app, ctl, _rx) = test_app();

        app.handle(
            AppEvent::Term(Event::Paste("hello\nworld".to_string())),
            &ctl,
        );
        app.handle(
            AppEvent::Term(Event::Paste(" literal \u{1b}[99;5u".to_string())),
            &ctl,
        );

        // The composer is multi-line, so the pasted break survives (a CRLF or
        // a bare CR from iTerm2-style terminals lands as a plain `\n`).
        assert_eq!(
            app.input.buf(),
            "hello\nworld literal \u{1b}[99;5u",
            "a paste keeps its line structure"
        );
        assert!(!app.quit);
    }

    #[test]
    fn a_pasted_crlf_lands_as_one_newline_and_never_sends() {
        let (mut app, ctl, _rx) = test_app();

        app.handle(
            AppEvent::Term(Event::Paste("fn main() {\r\n    run();\r\n}\r".to_string())),
            &ctl,
        );

        assert_eq!(
            app.input.buf(),
            "fn main() {\n    run();\n}\n",
            "CRLF and a trailing CR normalize to `\\n`"
        );
        assert!(
            app.transcript.cells.is_empty(),
            "a multi-line paste must not submit the draft"
        );
    }

    /// ↑ recalls the input history from a *non-empty* draft once the caret is
    /// already on the first visual row, and ↓ past the newest entry puts the
    /// stashed draft back.
    #[test]
    fn up_at_the_first_row_recalls_history_and_down_restores_the_draft() {
        let (mut app, ctl, _rx) = test_app();
        app.input.history.push("first prompt".into());
        app.input.history.push("second prompt".into());

        app.input.set("half-typed".into());
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &ctl);
        assert_eq!(app.input.buf(), "second prompt");
        assert_eq!(app.input.hist_pos, Some(1));

        // While browsing, ↑/↓ keep walking the history (no caret motion).
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &ctl);
        assert_eq!(app.input.buf(), "first prompt");
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &ctl);
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &ctl);
        assert_eq!(app.input.buf(), "half-typed", "the draft was stashed");
        assert_eq!(app.input.hist_pos, None);

        // A multi-line draft moves the caret first; only the top row recalls.
        app.input.set("one\ntwo".into());
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &ctl);
        assert_eq!(app.input.buf(), "one\ntwo", "the caret stayed in the draft");
        assert_eq!(app.input.hist_pos, None, "no recall while the caret moves");
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &ctl);
        assert_eq!(app.input.buf(), "second prompt");
    }

    #[test]
    fn resetting_the_session_releases_a_pending_first_prompt() {
        let (mut app, ctl, _rx) = test_app();
        app.send_agent_text("old session".into(), &ctl);

        app.reset_session_ui();
        app.send_agent_text("new session".into(), &ctl);

        assert_eq!(app.queued, 0);
        assert!(matches!(
            app.transcript.cells.last().map(|cell| &cell.kind),
            Some(crate::transcript::CellKind::User {
                text,
                delivery: crate::transcript::Delivery::Delivered,
            }) if text == "new session"
        ));
    }

    #[test]
    fn resetting_the_session_discards_unsettled_steer_bookkeeping() {
        let (mut app, ctl, _rx) = test_app();
        app.state = RunState::Running;
        app.input.set("old steer".into());
        app.send_now(&ctl);
        let message_id = *app
            .queue
            .steering
            .keys()
            .next()
            .expect("steer is awaiting settlement");

        app.reset_session_ui();
        app.handle(
            AppEvent::Ctl(CtlEvent::SteerSettled {
                message_id,
                deferred: true,
            }),
            &ctl,
        );

        assert!(app.queue.steering.is_empty());
        assert_eq!(app.queued, 0, "late settlement cannot taint a new session");
        assert!(app.queue.rows.is_empty());
    }

    #[test]
    fn runtime_exit_discards_delivery_state_owned_by_the_dead_actor() {
        let (mut app, ctl, _rx) = test_app();
        app.state = RunState::Running;
        app.send_agent_text("queued followup".into(), &ctl);
        app.input.set("unsettled steer".into());
        app.send_now(&ctl);
        assert_eq!(app.queued, 1);
        assert_eq!(app.queue.steering.len(), 1);

        app.handle(AppEvent::RuntimeExited(Some(1)), &ctl);

        assert_eq!(app.queued, 0);
        assert!(app.queue.rows.is_empty());
        assert!(app.queue.steering.is_empty());
        assert!(
            app.transcript.cells.iter().all(|cell| !matches!(
                &cell.kind,
                crate::transcript::CellKind::User {
                    delivery: crate::transcript::Delivery::Queued,
                    ..
                }
            )),
            "a dead queue's echoes stop claiming they are queued"
        );
    }

    #[test]
    fn interrupted_keeps_client_followups_queued() {
        let (mut app, ctl, _rx) = test_app();
        app.state = RunState::Running;
        app.state_note = "cancelling".into();
        app.send_agent_text("first followup".into(), &ctl);
        app.handle(AppEvent::Ctl(CtlEvent::Interrupted), &ctl);
        assert!(matches!(app.state, RunState::Idle));
        assert_eq!(app.queued, 1);
        assert!(app.state_note.is_empty());

        app.send_agent_text("second followup".into(), &ctl);
        assert_eq!(
            app.queued, 2,
            "new input joins the surviving FIFO while the actor advances it"
        );
        assert!(matches!(
            app.transcript.cells.last().map(|cell| &cell.kind),
            Some(crate::transcript::CellKind::User {
                delivery: crate::transcript::Delivery::Queued,
                ..
            })
        ));
    }

    #[test]
    fn interrupted_turn_renders_one_specific_terminal_notice() {
        let (mut app, ctl, _rx) = test_app();
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::TurnEnd {
                session: app.session_id.clone(),
                turn: 1,
                error: None,
                usage: Default::default(),
                kind: abylab_backend::TurnStatus::Interrupted,
            }),
            &ctl,
        );
        app.handle(AppEvent::Ctl(CtlEvent::Interrupted), &ctl);

        let notices = app
            .transcript
            .cells
            .iter()
            .filter_map(|cell| match &cell.kind {
                crate::transcript::CellKind::Notice { text, .. } if text.contains("interrupt") => {
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(notices, ["interrupted — turn cancelled"]);
    }

    #[test]
    fn staged_input_joins_a_surviving_fifo_after_interrupt() {
        let (mut app, ctl, _rx) = test_app();
        app.state = RunState::Running;
        app.send_agent_text("first followup".into(), &ctl);
        app.handle(AppEvent::Ctl(CtlEvent::Interrupted), &ctl);

        app.send_staged(
            vec![StagedBlock::Image(crate::attachments::Attachment {
                id: crate::attachments::KITTY_ID_BASE + 1,
                token: "[image 1]".into(),
                name: "shot.png".into(),
                path: "clipboard".into(),
                media_type: "image/png".into(),
                data: std::sync::Arc::from([1_u8, 2, 3]),
            })],
            &ctl,
        );

        assert_eq!(app.queued, 2);
        assert_eq!(app.queue.rows.len(), 2);
        assert!(matches!(
            app.transcript.cells.last().map(|cell| &cell.kind),
            Some(crate::transcript::CellKind::Image {
                delivery: crate::transcript::Delivery::Queued,
                ..
            })
        ));
    }

    #[test]
    fn send_now_can_steer_while_a_surviving_fifo_is_advancing() {
        let (mut app, ctl, _rx) = test_app();
        app.state = RunState::Running;
        app.send_agent_text("ordinary followup".into(), &ctl);
        app.handle(AppEvent::Ctl(CtlEvent::Interrupted), &ctl);
        app.input.set("urgent correction".into());

        app.send_now(&ctl);

        assert_eq!(app.queued, 1);
        assert_eq!(app.queue.steering.len(), 1);
        assert!(matches!(
            app.transcript.cells.last().map(|cell| &cell.kind),
            Some(crate::transcript::CellKind::User {
                text,
                delivery: crate::transcript::Delivery::Steering,
            }) if text == "urgent correction"
        ));
    }

    /// `⌥↑` lists the queued follow-ups; entering one loads it into the
    /// composer, and enter saves the edit back into the same FIFO slot.
    #[test]
    fn alt_up_edits_a_queued_prompt_in_place() {
        let (mut app, _demo, _rx) = test_app();
        let (ctl, commands) = crate::controller::test_controller();
        app.state = RunState::Running;
        app.send_agent_text("first followup".into(), &ctl);
        app.send_agent_text("second followup".into(), &ctl);
        let kept_id = app.queue.rows[1].id;

        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT), &ctl);
        let picker = app.picker.as_ref().expect("queue picker");
        assert!(matches!(picker.kind, PickerKind::Queue));
        assert_eq!(picker.items.len(), 2);
        assert_eq!(picker.items[1].label, "second followup");
        assert!(
            picker.items[1].meta.contains("#2"),
            "{}",
            picker.items[1].meta
        );

        // ↓ then enter opens the second item for editing.
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &ctl);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);
        assert!(app.picker.is_none(), "the picker closed on enter");
        assert_eq!(app.input.buf(), "second followup");
        assert!(app.queue.edit.is_some());
        assert_eq!(app.queue.rows.len(), 2, "the item keeps its slot");

        // Enter saves: the item is replaced in place and nothing was sent.
        app.input.set("second followup, revised".into());
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);
        assert!(app.queue.edit.is_none());
        assert!(app.input.is_empty());
        assert_eq!(app.queued, 2);
        assert_eq!(app.queue.rows[1].id, kept_id, "the slot is unchanged");
        assert!(
            matches!(&app.queue.rows[1].blocks[..], [StagedBlock::Text(text)] if text == "second followup, revised"),
            "the edit replaced the blocks"
        );
        let sent: Vec<Cmd> = std::iter::from_fn(|| commands.try_recv().ok()).collect();
        assert!(
            sent.iter()
                .all(|cmd| matches!(cmd, Cmd::Queue { .. } | Cmd::UpdateQueue { .. })),
            "editing never sends a message: {sent:?}"
        );
        assert!(
            sent.iter().any(|cmd| matches!(
                cmd,
                Cmd::UpdateQueue { item_id, action: crate::bus::QueueAction::Edit(text), .. }
                    if *item_id == kept_id && text == "second followup, revised"
            )),
            "the host is told what the row now says: {sent:?}"
        );
    }

    /// Saving an edit repaints the item's echo: the timeline shows what the
    /// queue would send, in the same place, while the prompts around it keep
    /// their own bubbles and indices.
    #[test]
    fn saving_an_edit_repaints_the_queued_echo_in_place() {
        let (mut app, _demo, _rx) = test_app();
        let (ctl, commands) = crate::controller::test_controller();
        let echo_texts = |app: &App| -> Vec<String> {
            app.transcript
                .cells
                .iter()
                .filter_map(|cell| match &cell.kind {
                    crate::transcript::CellKind::User { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect()
        };
        app.state = RunState::Running;
        app.send_agent_text("first".into(), &ctl);
        app.send_agent_text("typo here".into(), &ctl);
        app.send_agent_text("third".into(), &ctl);
        assert_eq!(echo_texts(&app), ["first", "typo here", "third"]);

        let id = app.queue.rows[1].id;
        app.begin_queue_edit(&id.to_string(), &ctl);
        app.input.set("fixed".into());
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);

        assert!(app.queue.edit.is_none());
        assert_eq!(app.queued, 3, "an edit is not a send and not a delete");
        assert_eq!(
            echo_texts(&app),
            ["first", "fixed", "third"],
            "the edited bubble shows the new text, in its own place"
        );
        assert_eq!(
            app.queue.rows[1].cells.len(),
            1,
            "the run matches the item's blocks"
        );
        for cell in app.queue.rows[1].cells.clone() {
            assert!(
                matches!(
                    &app.transcript.cells[cell].kind,
                    crate::transcript::CellKind::User { text, delivery: crate::transcript::Delivery::Queued } if text == "fixed"
                ),
                "the queue points at the repainted bubble (cell {cell})"
            );
        }
        let sent: Vec<Cmd> = std::iter::from_fn(|| commands.try_recv().ok()).collect();
        assert!(
            sent.iter().any(|cmd| matches!(
                cmd,
                Cmd::UpdateQueue {
                    action: crate::bus::QueueAction::Edit(text),
                    ..
                } if text == "fixed"
            )),
            "the host is told what the row now says: {sent:?}"
        );
    }

    /// Esc cancels an edit and leaves the item alone; ctrl+d arms and then
    /// deletes it. Neither path sends anything.
    #[test]
    fn queue_edit_cancels_or_deletes_without_sending() {
        let (mut app, _demo, _rx) = test_app();
        let (ctl, commands) = crate::controller::test_controller();
        app.state = RunState::Running;
        app.send_agent_text("keep me".into(), &ctl);
        let id = app.queue.rows[0].id;
        app.begin_queue_edit(&id.to_string(), &ctl);
        app.input.set("changed my mind".into());

        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &ctl);
        assert!(app.queue.edit.is_none(), "esc cancelled the edit");
        assert!(app.input.is_empty(), "the draft is dropped");
        assert!(
            matches!(&app.queue.rows[0].blocks[..], [StagedBlock::Text(text)] if text == "keep me"),
            "the queued item is untouched"
        );
        assert_eq!(app.queued, 1);

        // ctrl+d asks once, then deletes.
        app.begin_queue_edit(&id.to_string(), &ctl);
        app.handle_key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
            &ctl,
        );
        assert!(app.queue.edit.is_some(), "the first press only arms");
        assert_eq!(app.queue.rows.len(), 1);
        app.handle_key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
            &ctl,
        );
        assert!(app.queue.edit.is_none());
        assert!(app.queue.rows.is_empty(), "the second press deleted it");
        assert_eq!(app.queued, 0);
        let sent: Vec<Cmd> = std::iter::from_fn(|| commands.try_recv().ok()).collect();
        assert!(
            sent.iter().any(|cmd| matches!(
                cmd,
                Cmd::UpdateQueue {
                    action: crate::bus::QueueAction::Remove,
                    ..
                }
            )),
            "the host is told the row is gone: {sent:?}"
        );
        assert!(
            !sent
                .iter()
                .any(|cmd| matches!(cmd, Cmd::Prompt { .. } | Cmd::Steer { .. })),
            "deleting never sends a message: {sent:?}"
        );
    }

    /// Deleting a queued prompt takes its echo out of the timeline with it: the
    /// bubble never left the client, so leaving it behind as `queued` (or as a
    /// plain, delivered-looking prompt) would both be wrong. The prompts behind
    /// it keep their own bubbles, and the queue is remapped onto their new
    /// indices.
    #[test]
    fn deleting_a_queued_prompt_drops_its_echo_and_remaps_the_rest() {
        let (mut app, _demo, _rx) = test_app();
        let (ctl, commands) = crate::controller::test_controller();
        let queued_echoes = |app: &App| -> Vec<String> {
            app.transcript
                .cells
                .iter()
                .filter_map(|cell| match &cell.kind {
                    crate::transcript::CellKind::User {
                        text,
                        delivery: crate::transcript::Delivery::Queued,
                    } => Some(text.clone()),
                    _ => None,
                })
                .collect()
        };
        app.state = RunState::Running;
        app.send_agent_text("delete me".into(), &ctl);
        app.send_agent_text("keep me".into(), &ctl);
        assert_eq!(queued_echoes(&app), ["delete me", "keep me"]);

        let id = app.queue.rows[0].id;
        app.begin_queue_edit(&id.to_string(), &ctl);
        for _ in 0..2 {
            app.handle_key(
                KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
                &ctl,
            );
        }

        assert_eq!(app.queued, 1, "one item left in the queue");
        assert_eq!(app.queue.rows.len(), 1);
        assert_eq!(
            queued_echoes(&app),
            ["keep me"],
            "the deleted echo left the timeline, the survivor stayed"
        );
        assert_eq!(app.transcript.cells.len(), 1, "only its own bubble is left");
        for cell in app.queue.rows[0].cells.clone() {
            assert!(
                matches!(
                    &app.transcript.cells[cell].kind,
                    crate::transcript::CellKind::User { text, delivery: crate::transcript::Delivery::Queued } if text == "keep me"
                ),
                "the queue still points at its own bubble (cell {cell})"
            );
        }
        let sent: Vec<Cmd> = std::iter::from_fn(|| commands.try_recv().ok()).collect();
        assert!(
            sent.iter().any(|cmd| matches!(
                cmd,
                Cmd::UpdateQueue {
                    action: crate::bus::QueueAction::Remove,
                    ..
                }
            )),
            "the host is told the row is gone: {sent:?}"
        );
    }

    /// The queue list deletes rows itself, without the editor round-trip:
    /// `ctrl+d` arms the highlighted row (the row says so), the second press
    /// drops it, and the dialog stays open on the row that took its place — so
    /// several queued prompts can go without re-opening the selector.
    #[test]
    fn the_queue_picker_deletes_the_highlighted_row_in_place() {
        let (mut app, _demo, _rx) = test_app();
        let (ctl, commands) = crate::controller::test_controller();
        let queued_echoes = |app: &App| -> Vec<String> {
            app.transcript
                .cells
                .iter()
                .filter_map(|cell| match &cell.kind {
                    crate::transcript::CellKind::User {
                        text,
                        delivery: crate::transcript::Delivery::Queued,
                    } => Some(text.clone()),
                    _ => None,
                })
                .collect()
        };
        let ctrl_d = || KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
        app.state = RunState::Running;
        app.send_agent_text("drop me".into(), &ctl);
        app.send_agent_text("keep me".into(), &ctl);
        app.send_agent_text("keep me too".into(), &ctl);

        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT), &ctl);
        let head = app.picker.as_ref().expect("queue picker").items[0]
            .id
            .clone();
        app.handle_key(ctrl_d(), &ctl);
        assert_eq!(
            app.queue_delete_armed.as_deref(),
            Some(head.as_str()),
            "the first press arms the highlighted row"
        );
        assert!(
            app.picker.as_ref().unwrap().items[0]
                .meta
                .contains("ctrl+d"),
            "the armed row says what the next press does"
        );
        assert_eq!(app.queue.rows.len(), 3, "the first press only asks");

        // ↓ walks off the row and takes the arming with it: `ctrl+d` names the
        // row under the highlight, never the one the user left behind.
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &ctl);
        assert!(
            app.queue_delete_armed.is_none(),
            "moving the highlight disarms"
        );
        app.handle_key(ctrl_d(), &ctl);
        assert_eq!(app.queue.rows.len(), 3, "arming again deletes nothing");

        // Second press: the row goes, its echo leaves the timeline with it, and
        // the dialog stays open on the row that moved up into its place.
        app.handle_key(ctrl_d(), &ctl);
        assert_eq!(app.queued, 2);
        assert_eq!(queued_echoes(&app), ["drop me", "keep me too"]);
        let picker = app.picker.as_ref().expect("the list stays open");
        assert_eq!(picker.sel, 1, "the highlight follows the survivor");
        assert_eq!(picker.items[1].label, "keep me too");
        assert!(app.queue_delete_armed.is_none(), "the arming is spent");

        // Two more rounds empty the queue; the last delete closes the dialog.
        for _ in 0..2 {
            app.handle_key(ctrl_d(), &ctl);
            app.handle_key(ctrl_d(), &ctl);
        }
        assert!(app.queue.rows.is_empty());
        assert_eq!(app.queued, 0);
        assert!(queued_echoes(&app).is_empty(), "no echo outlives its item");
        assert!(app.picker.is_none(), "an empty list is not a dialog");
        let sent: Vec<Cmd> = std::iter::from_fn(|| commands.try_recv().ok()).collect();
        assert_eq!(
            sent.iter()
                .filter(|cmd| matches!(
                    cmd,
                    Cmd::UpdateQueue {
                        action: crate::bus::QueueAction::Remove,
                        ..
                    }
                ))
                .count(),
            3,
            "every delete told the host: {sent:?}"
        );
        assert!(
            !sent
                .iter()
                .any(|cmd| matches!(cmd, Cmd::Prompt { .. } | Cmd::Steer { .. })),
            "deleting never sends a message: {sent:?}"
        );
    }

    /// Editing a row does not pause the host: the FIFO is the driver's, and it
    /// drains at its own turn boundaries. A row that is delivered while the
    /// editor is open leaves the view, and saving the edit says so instead of
    /// resurrecting it.
    #[test]
    fn an_edit_does_not_pause_the_hosts_drain() {
        let (mut app, _demo, _rx) = test_app();
        let (ctl, commands) = crate::controller::test_controller();
        app.state = RunState::Running;
        app.send_agent_text("head".into(), &ctl);
        app.send_agent_text("tail".into(), &ctl);
        let head = app.queue.rows[0].id;
        app.begin_queue_edit(&head.to_string(), &ctl);

        app.handle(
            AppEvent::Ui(crate::events::UiEvent::SessionStatus {
                session: "dsh-test".into(),
                running: false,
            }),
            &ctl,
        );

        assert_eq!(app.queued, 2, "nothing moved the view");
        let sent: Vec<Cmd> = std::iter::from_fn(|| commands.try_recv().ok()).collect();
        assert!(
            sent.iter().all(|cmd| matches!(cmd, Cmd::Queue { .. })),
            "the client hands nothing to the driver: the host drains the FIFO"
        );

        // The host delivers the head while the editor is open.
        app.handle(
            AppEvent::Ctl(CtlEvent::QueueClaimed { item_id: head }),
            &ctl,
        );
        assert_eq!(app.queued, 1, "the delivered row left the view");

        // Saving now finds nothing to edit: the honest answer is a tip, not a
        // resurrected row.
        app.input.set("head, revised".into());
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);
        assert!(app.queue.edit.is_none(), "the editor closed");
        assert_eq!(app.queued, 1, "the delivered row stayed delivered");
        assert!(
            app.tip
                .as_ref()
                .is_some_and(|(tip, _)| tip.contains("already left the queue")),
            "{:?}",
            app.tip
        );
    }
    /// Home stores the `usize::MAX` top sentinel until the next draw clamps
    /// it; a scroll batched before that draw resolves against the last layout
    /// instead of casting the sentinel to -1.
    #[test]
    fn a_scroll_after_jump_to_top_is_relative_to_the_top() {
        let (mut app, _demo, _rx) = test_app();
        app.chat_view.total = 100;
        app.chat_view.area = ratatui::layout::Rect::new(0, 0, 80, 10);

        app.scroll_up = usize::MAX;
        app.scroll_by(-2);
        assert_eq!(app.scroll_up, 88, "the top, minus the delta");

        app.scroll_up = usize::MAX;
        app.scroll_by(5);
        assert_eq!(app.scroll_up, 95, "up from the top stays at the top");
    }
    fn ask_options() -> Vec<crate::bus::PermissionAskOption> {
        vec![
            crate::bus::PermissionAskOption {
                option_id: "reject".into(),
                kind: "reject_once".into(),
                name: "Reject".into(),
            },
            crate::bus::PermissionAskOption {
                option_id: "allow".into(),
                kind: "allow_once".into(),
                name: "Allow once".into(),
            },
        ]
    }

    fn user_question(options: &[&str], multi_select: bool) -> abylab_backend::UserQuestion {
        abylab_backend::UserQuestion {
            id: "choice".into(),
            question: "What should I do?".into(),
            header: Some("Choose".into()),
            options: options
                .iter()
                .map(|label| abylab_backend::UserQuestionOption {
                    label: (*label).into(),
                    description: None,
                })
                .collect(),
            multi_select,
        }
    }

    #[test]
    fn task_question_answers_yes_no_and_multi_select() {
        let (mut app, ctl, _rx) = test_app();
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.handle(
            AppEvent::UserQuestion {
                session: app.session_id.clone(),
                question: user_question(&["Yes", "No"], false),
                reply: tx,
            },
            &ctl,
        );
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &ctl);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);
        assert_eq!(rx.blocking_recv().unwrap().unwrap().selected, ["No"]);

        let (tx, rx) = tokio::sync::oneshot::channel();
        app.handle(
            AppEvent::UserQuestion {
                session: app.session_id.clone(),
                question: user_question(&["A", "B"], true),
                reply: tx,
            },
            &ctl,
        );
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &ctl);
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &ctl);
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &ctl);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);
        assert_eq!(rx.blocking_recv().unwrap().unwrap().selected, ["A", "B"]);
    }

    #[test]
    fn task_question_accepts_text_and_cancel() {
        let (mut app, ctl, _rx) = test_app();
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.handle(
            AppEvent::UserQuestion {
                session: app.session_id.clone(),
                question: user_question(&[], false),
                reply: tx,
            },
            &ctl,
        );
        app.handle_key(KeyEvent::new(KeyCode::Char('好'), KeyModifiers::NONE), &ctl);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);
        assert_eq!(
            rx.blocking_recv().unwrap().unwrap().custom.as_deref(),
            Some("好")
        );

        let (tx, rx) = tokio::sync::oneshot::channel();
        app.handle(
            AppEvent::UserQuestion {
                session: app.session_id.clone(),
                question: user_question(&["Yes", "No"], false),
                reply: tx,
            },
            &ctl,
        );
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &ctl);
        assert_eq!(rx.blocking_recv().unwrap(), None);

        let (tx, rx) = tokio::sync::oneshot::channel();
        app.handle(
            AppEvent::UserQuestion {
                session: app.session_id.clone(),
                question: user_question(&["Yes", "No"], false),
                reply: tx,
            },
            &ctl,
        );
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::SessionStatus {
                session: app.session_id.clone(),
                running: false,
            }),
            &ctl,
        );
        assert!(app.user_question.is_none());
        assert!(rx.blocking_recv().is_err());
    }

    #[test]
    fn concurrent_task_questions_are_answered_in_arrival_order() {
        let (mut app, ctl, _rx) = test_app();
        let mut replies = Vec::new();
        for id in ["first", "cancelled", "last"] {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let mut question = user_question(&["Yes"], false);
            question.id = id.into();
            app.handle(
                AppEvent::UserQuestion {
                    session: app.session_id.clone(),
                    question,
                    reply: tx,
                },
                &ctl,
            );
            replies.push(rx);
        }
        assert_eq!(app.user_question.as_ref().unwrap().question.id, "first");
        assert_eq!(app.pending_user_questions.len(), 2);

        drop(replies.remove(1));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);
        assert_eq!(
            replies.remove(0).blocking_recv().unwrap().unwrap().selected,
            ["Yes"]
        );
        assert_eq!(app.user_question.as_ref().unwrap().question.id, "last");
        assert!(app.pending_user_questions.is_empty());

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);
        assert_eq!(
            replies.remove(0).blocking_recv().unwrap().unwrap().selected,
            ["Yes"]
        );
        assert!(app.user_question.is_none());
    }

    #[test]
    fn parent_idle_does_not_cancel_a_running_childs_question() {
        let (mut app, ctl, _rx) = test_app();
        app.apply_ui(crate::events::UiEvent::SubagentStarted {
            parent: app.session_id.clone(),
            child: "child-1".into(),
            label: None,
        });
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.handle(
            AppEvent::UserQuestion {
                session: "child-1".into(),
                question: user_question(&["Yes"], false),
                reply: tx,
            },
            &ctl,
        );
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::SessionStatus {
                session: app.session_id.clone(),
                running: false,
            }),
            &ctl,
        );
        assert!(app.user_question.is_some());
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);
        assert_eq!(rx.blocking_recv().unwrap().unwrap().selected, ["Yes"]);
    }

    #[test]
    fn permission_ask_keeps_paste_out_of_hidden_task_question() {
        let (mut app, ctl, _rx) = test_app();
        let (question_tx, question_rx) = tokio::sync::oneshot::channel();
        app.handle(
            AppEvent::UserQuestion {
                session: app.session_id.clone(),
                question: user_question(&[], false),
                reply: question_tx,
            },
            &ctl,
        );
        let (permission_tx, permission_rx) = tokio::sync::oneshot::channel();
        app.handle(
            AppEvent::PermissionAsk {
                session: app.session_id.clone(),
                title: "bash".into(),
                options: ask_options(),
                reply: permission_tx,
            },
            &ctl,
        );
        app.handle(AppEvent::Term(Event::Paste("hidden".into())), &ctl);
        assert!(app.user_question.as_ref().unwrap().custom.is_empty());
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);
        assert!(matches!(
            permission_rx.blocking_recv().unwrap(),
            PermissionAskReply::Selected(_)
        ));
        assert!(app.user_question.is_some());
        app.handle(AppEvent::Term(Event::Paste("visible".into())), &ctl);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);
        assert_eq!(
            question_rx
                .blocking_recv()
                .unwrap()
                .unwrap()
                .custom
                .as_deref(),
            Some("visible")
        );
    }

    #[test]
    fn task_question_recovers_keys_wrapped_as_terminal_paste() {
        let (mut app, ctl, _rx) = test_app();
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.handle(
            AppEvent::UserQuestion {
                session: app.session_id.clone(),
                question: user_question(&[], false),
                reply: tx,
            },
            &ctl,
        );
        app.handle(AppEvent::Term(Event::Paste("\u{1b}[99;5u".into())), &ctl);
        assert!(app.user_question.is_none());
        assert_eq!(rx.blocking_recv().unwrap(), None);
    }

    #[test]
    fn acp_permission_ask_enter_selects_option_id() {
        let (mut app, ctl, _rx) = test_app();
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.handle(
            AppEvent::PermissionAsk {
                session: app.session_id.clone(),
                title: "bash".into(),
                options: ask_options(),
                reply: tx,
            },
            &ctl,
        );
        let ask = app.permission_ask.as_ref().expect("overlay opens");
        assert_eq!(ask.title, "bash");
        assert_eq!(ask.sel, 1, "allow_once is preselected, not auto-chosen");
        assert_eq!(ask.options[0].name, "Reject");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);
        assert!(app.permission_ask.is_none());
        assert_eq!(
            rx.blocking_recv().expect("reply"),
            crate::bus::PermissionAskReply::Selected("allow".into())
        );
    }
    #[test]
    fn acp_permission_ask_esc_cancels() {
        let (mut app, ctl, _rx) = test_app();
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.handle(
            AppEvent::PermissionAsk {
                session: app.session_id.clone(),
                title: "bash".into(),
                options: ask_options(),
                reply: tx,
            },
            &ctl,
        );
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &ctl);
        assert!(app.permission_ask.is_none());
        assert_eq!(
            rx.blocking_recv().expect("reply"),
            crate::bus::PermissionAskReply::Cancelled
        );
    }

    #[test]
    fn concurrent_permission_asks_are_answered_in_arrival_order() {
        let (mut app, ctl, _rx) = test_app();
        let mut replies = Vec::new();
        for title in ["bash", "cancelled", "web_search"] {
            let (tx, rx) = tokio::sync::oneshot::channel();
            app.handle(
                AppEvent::PermissionAsk {
                    session: app.session_id.clone(),
                    title: title.into(),
                    options: ask_options(),
                    reply: tx,
                },
                &ctl,
            );
            replies.push(rx);
        }
        assert_eq!(app.permission_ask.as_ref().unwrap().title, "bash");
        assert_eq!(app.pending_permission_asks.len(), 2);

        drop(replies.remove(1));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);
        assert_eq!(
            replies.remove(0).blocking_recv().unwrap(),
            PermissionAskReply::Selected("allow".into())
        );
        assert_eq!(app.permission_ask.as_ref().unwrap().title, "web_search");
        assert!(app.pending_permission_asks.is_empty());

        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &ctl);
        assert_eq!(
            replies.remove(0).blocking_recv().unwrap(),
            PermissionAskReply::Cancelled
        );
        assert!(app.permission_ask.is_none());
    }
    /// `/skill` with no argument renders the catalog the agent discovered,
    /// source file and all; its empty state names the directory instead of
    /// reading as "this build has no skills".
    #[test]
    fn bare_skill_command_lists_the_catalog_or_the_root() {
        let (mut app, _ctl, _rx) = test_app();
        let (ctl, _commands) = crate::controller::test_controller();
        app.skills = vec![
            crate::bus::SkillInfo {
                name: "deploy".into(),
                description: "ship it".into(),
                input_hint: Some("<env>".into()),
                source: Some("/w/.abylab/skills/deploy/SKILL.md".into()),
            },
            crate::bus::SkillInfo {
                name: "triage".into(),
                description: "sort the inbox".into(),
                input_hint: None,
                source: None,
            },
        ];
        app.run_slash("skill", "", &ctl);
        let overlay = app.view_overlay.as_ref().expect("/skill opens a card");
        assert!(
            !SLASH_COMMANDS
                .iter()
                .any(|command| command.name == "skills"),
            "the listing is `/skill`'s empty-argument surface, not its own command"
        );
        assert_eq!(overlay.title, "Skills");
        let frame = crate::ui::dump_frame(&mut app, 100, 40);
        assert!(frame.contains("/deploy <env>"), "usage missing:\n{frame}");
        assert!(frame.contains("ship it"), "description missing:\n{frame}");
        assert!(
            frame.contains("deploy/SKILL.md"),
            "the source file is shown:\n{frame}"
        );
        assert!(
            frame.contains("/triage"),
            "a hintless skill shows bare:\n{frame}"
        );

        let (mut empty, _empty_ctl, _rx) = test_app();
        let (empty_ctl, _commands) = crate::controller::test_controller();
        empty.run_slash("skill", "", &empty_ctl);
        let frame = crate::ui::dump_frame(&mut empty, 100, 40);
        assert!(frame.contains("no skills in this workspace"), "{frame}");
        assert!(
            frame.contains(&format!("{}/.agents/skills", empty.cfg.workspace)),
            "the one discovery root is named:\n{frame}"
        );
        assert!(
            !frame.contains(&empty.cfg.home),
            "the home directory is not a skills root any more:\n{frame}"
        );
    }
    /// `/clear` empties the timeline, so the client's cell indices must go
    /// with it: a later delete of a queued prompt used to splice whatever cell
    /// now sat at the stale index.
    #[test]
    fn clearing_the_scrollback_forgets_client_cell_indices() {
        let (mut app, _demo, _rx) = test_app();
        let (ctl, _commands) = crate::controller::test_controller();
        app.state = RunState::Running;
        app.send_agent_text("queued".into(), &ctl);
        assert_eq!(app.queue.rows[0].cells.len(), 1);

        app.dispatch(Action::ClearScrollback, &ctl);
        assert!(
            app.queue.rows[0].cells.is_empty(),
            "the cleared timeline's index is dropped"
        );

        // New cells land where the old index pointed; deleting the queued
        // prompt must not touch them.
        app.transcript
            .push_user("unrelated".into(), crate::transcript::Delivery::Delivered);
        let unrelated = app.transcript.cells.len() - 1;
        app.drop_queued_prompt(0, &ctl);
        assert_eq!(app.queue.rows.len(), 0);
        assert_eq!(app.transcript.cells.len(), 2, "the notice and the bubble");
        assert!(matches!(
            &app.transcript.cells[unrelated].kind,
            crate::transcript::CellKind::User { text, .. } if text == "unrelated"
        ));
    }
    /// Interrupting a running turn is a two-press chord, like ctrl+c quit: a
    /// lone esc only arms (and says so) — nothing is cancelled, nothing is
    /// sent — and the draft survives either way.
    #[test]
    fn esc_interrupts_a_running_turn_on_the_second_press() {
        let (mut app, _demo_ctl, _rx) = test_app();
        let (ctl, commands) = crate::controller::test_interruptible_controller();
        app.state = RunState::Running;
        app.input.set("a draft that must survive".into());

        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &ctl);
        assert!(app.esc_armed.is_some(), "the first esc arms the chord");
        assert_eq!(app.state, RunState::Running, "nothing cancelled yet");
        assert!(
            app.tip
                .as_ref()
                .is_some_and(|(tip, _)| tip.contains("again")),
            "the armed chord says so: {:?}",
            app.tip
        );
        assert!(
            matches!(
                commands.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ),
            "the first press must not reach the driver"
        );
        assert_eq!(app.input.buf(), "a draft that must survive");

        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &ctl);
        assert!(app.esc_armed.is_none(), "the chord is spent");
        assert_eq!(app.state_note, "cancelling");
        assert!(
            matches!(commands.try_recv(), Ok(Cmd::Interrupt { .. })),
            "the second press cancels the turn"
        );
        assert_eq!(
            app.input.buf(),
            "a draft that must survive",
            "esc never touches the draft while a turn runs"
        );
    }

    /// A first press older than the window never counts: esc re-arms instead
    /// of interrupting, and the tick disarms a stale arm.
    #[test]
    fn a_stale_esc_press_does_not_interrupt() {
        let (mut app, _demo_ctl, _rx) = test_app();
        let (ctl, commands) = crate::controller::test_interruptible_controller();
        app.state = RunState::Running;

        app.esc_armed = Some(Instant::now() - DOUBLE_PRESS_WINDOW - Duration::from_millis(1));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &ctl);
        assert!(
            matches!(
                commands.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ),
            "an expired arm never interrupts"
        );
        assert_eq!(app.state, RunState::Running);
        assert!(app.esc_armed.is_some(), "it re-arms from now");

        app.esc_armed = Some(Instant::now() - DOUBLE_PRESS_WINDOW - Duration::from_millis(1));
        app.tick();
        assert!(app.esc_armed.is_none(), "tick drops the stale arm");
    }

    #[test]
    fn ctrl_c_while_running_never_interrupts_and_two_empty_presses_quit() {
        let (mut app, _demo_ctl, _rx) = test_app();
        let (ctl, commands) = crate::controller::test_interruptible_controller();
        app.state = RunState::Running;

        app.handle_ctrl_c(&ctl);
        assert!(
            app.ctrl_c_armed.is_some(),
            "an empty Ctrl+C should arm quit even while the turn is running"
        );
        assert!(!app.quit);
        assert_eq!(app.state, RunState::Running);
        assert!(
            matches!(
                commands.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ),
            "Ctrl+C must not send Cmd::Interrupt"
        );

        app.handle_ctrl_c(&ctl);
        assert!(app.quit);
    }
    #[test]
    fn ctrl_c_while_starting_without_a_prompt_quits_after_two_empty_presses() {
        let (mut app, ctl, _rx) = test_app();
        app.state = RunState::Starting;

        app.handle_ctrl_c(&ctl);
        assert!(!app.quit, "the first empty Ctrl+C arms the idle quit chord");

        app.handle_ctrl_c(&ctl);
        assert!(
            app.quit,
            "startup without an active turn uses the two-press chord"
        );
    }
    #[test]
    fn ctrl_c_with_a_draft_clears_it_before_starting_a_fresh_double_press_to_quit() {
        let (mut app, ctl, _rx) = test_app();
        app.ctrl_c_armed = Some(QuitChord {
            started: Instant::now(),
            presses: 1,
            required: 2,
        });
        app.input.set("unfinished draft".into());

        app.handle_ctrl_c(&ctl);
        assert!(app.input.is_empty());
        assert!(
            app.ctrl_c_armed.is_none(),
            "clearing is not the first quit press"
        );
        assert!(!app.quit);

        app.handle_ctrl_c(&ctl);
        assert!(app.ctrl_c_armed.is_some());
        assert!(!app.quit);

        app.handle_ctrl_c(&ctl);
        assert!(app.quit);
    }
    /// `ctrl+q` is a two-press quit chord: a lone chord only arms (and says
    /// so) — a stray keypress must never kill the session — and the second
    /// inside the window quits.
    #[test]
    fn ctrl_q_quits_on_the_second_press_inside_the_window() {
        let (mut app, ctl, _rx) = test_app();

        app.handle_key(
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL),
            &ctl,
        );
        assert!(app.quit_armed.is_some(), "the first ctrl+q arms the chord");
        assert!(!app.quit, "the first press never quits");
        assert!(
            app.tip
                .as_ref()
                .is_some_and(|(tip, _)| tip.contains("ctrl+q")),
            "the armed chord says so: {:?}",
            app.tip
        );

        app.handle_key(
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL),
            &ctl,
        );
        assert!(app.quit_armed.is_none(), "the chord is spent");
        assert!(app.quit, "the second press quits");
    }
    /// A first ctrl+q older than the window never counts: it re-arms from
    /// now, and `tick` drops the stale arm entirely.
    #[test]
    fn a_stale_ctrl_q_press_re_arms_instead_of_quitting() {
        let (mut app, ctl, _rx) = test_app();
        let stale = || {
            Some(QuitChord {
                started: Instant::now() - DOUBLE_PRESS_WINDOW - Duration::from_millis(1),
                presses: 1,
                required: 2,
            })
        };

        app.quit_armed = stale();
        app.handle_key(
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL),
            &ctl,
        );
        assert!(!app.quit, "an expired arm never quits");
        assert!(app.quit_armed.is_some(), "it re-arms from now");

        app.quit_armed = stale();
        app.tick();
        assert!(app.quit_armed.is_none(), "tick drops the stale arm");
    }
    #[test]
    fn direct_plan_mode_facts_fold_once_into_client_state() {
        let (mut app, ctl, _rx) = test_app();

        app.handle(
            AppEvent::Ui(crate::events::UiEvent::PlanMode {
                session: "dsh-test".into(),
                active: true,
            }),
            &ctl,
        );
        assert!(app.modes.plan);
        let cells_after_first = app.transcript.cells.len();

        app.handle(
            AppEvent::Ui(crate::events::UiEvent::PlanMode {
                session: "dsh-test".into(),
                active: true,
            }),
            &ctl,
        );
        assert_eq!(
            app.transcript.cells.len(),
            cells_after_first,
            "the same config_option_update is idempotent"
        );
    }
    /// The direct turn facts still drive the client lifecycle — the queue
    /// itself is only moved by the idle status now.
    #[test]
    fn direct_ui_turn_facts_update_client_lifecycle() {
        let (mut app, ctl, _rx) = test_app();
        app.state = RunState::Running;
        app.run_started = Some(Instant::now());
        app.state_note = "working".into();
        app.queue.rows.push_back(QueuedPrompt {
            id: 1,
            blocks: vec![StagedBlock::Text("followup".into())],
            cells: vec![],
        });
        app.queued = 1;

        app.handle(
            AppEvent::Ui(crate::events::UiEvent::TurnStart {
                session: "dsh-test".into(),
                turn: 1,
            }),
            &ctl,
        );
        assert_eq!(app.queued, 1, "a turn start never moves the queue");
        app.handle(
            AppEvent::Ctl(CtlEvent::PromptQueued {
                message_id: "dsh-test".into(),
            }),
            &ctl,
        );
        assert_eq!(app.queued, 1, "acceptance never moves the queue either");

        app.handle(
            AppEvent::Ui(crate::events::UiEvent::SessionStatus {
                session: "dsh-test".into(),
                running: false,
            }),
            &ctl,
        );
        assert_eq!(
            app.queued, 1,
            "the idle status leaves the row to the host, which drains it"
        );

        // The next turn end has an empty queue and settles back to idle.
        app.handle(
            AppEvent::Ctl(CtlEvent::PromptQueued {
                message_id: "dsh-test".into(),
            }),
            &ctl,
        );
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::SessionStatus {
                session: "dsh-test".into(),
                running: false,
            }),
            &ctl,
        );
        assert!(matches!(app.state, RunState::Idle));
        assert!(app.run_started.is_none());
        assert!(app.state_note.is_empty());
    }
    #[test]
    fn draft_split_does_not_append_chips_missing_from_the_draft() {
        let mut staged = crate::attachments::Staged::default();
        staged
            .add(
                crate::locale::Locale::En,
                "kept.png".into(),
                "/tmp/kept.png".into(),
                "image/png".into(),
                vec![1],
            )
            .unwrap();
        staged
            .add(
                crate::locale::Locale::En,
                "orphan.png".into(),
                "/tmp/orphan.png".into(),
                "image/png".into(),
                vec![2],
            )
            .unwrap();
        let blocks = split_draft_into_staged_blocks("hello [image 1]", staged.drain());
        assert_eq!(blocks.len(), 2);
        assert!(matches!(&blocks[0], StagedBlock::Text(t) if t == "hello"));
        assert!(matches!(&blocks[1], StagedBlock::Image(a) if a.name == "kept.png"));
    }
    #[test]
    fn draft_split_keeps_text_and_images_interleaved() {
        let mut staged = crate::attachments::Staged::default();
        staged
            .add(
                crate::locale::Locale::En,
                "a.png".into(),
                "/tmp/a.png".into(),
                "image/png".into(),
                vec![1],
            )
            .unwrap();
        staged
            .add(
                crate::locale::Locale::En,
                "b.png".into(),
                "/tmp/b.png".into(),
                "image/png".into(),
                vec![2],
            )
            .unwrap();
        let blocks =
            split_draft_into_staged_blocks("see [image 1] then [image 2] done", staged.drain());
        assert_eq!(blocks.len(), 5);
        assert!(matches!(&blocks[0], StagedBlock::Text(t) if t == "see"));
        assert!(matches!(&blocks[1], StagedBlock::Image(a) if a.name == "a.png"));
        assert!(matches!(&blocks[2], StagedBlock::Text(t) if t == " then "));
        assert!(matches!(&blocks[3], StagedBlock::Image(a) if a.name == "b.png"));
        assert!(matches!(&blocks[4], StagedBlock::Text(t) if t == "done"));
        let prompt = prompt_blocks_from_staged(&blocks);
        assert!(matches!(&prompt[0], crate::bus::PromptBlock::Text(t) if t == "see"));
        assert!(matches!(&prompt[1], crate::bus::PromptBlock::Image(a) if a.path == "/tmp/a.png"));
        assert!(matches!(&prompt[2], crate::bus::PromptBlock::Text(t) if t == " then "));
        assert!(matches!(&prompt[3], crate::bus::PromptBlock::Image(a) if a.path == "/tmp/b.png"));
        assert!(matches!(&prompt[4], crate::bus::PromptBlock::Text(t) if t == "done"));
    }
    /// An empty draft's enter promotes the FIFO head: a steer while the turn
    /// runs, and it waits for the idle status like any other send otherwise.
    #[test]
    fn empty_enter_sends_the_queue_head_now() {
        let (mut app, _demo, _rx) = test_app();
        let (ctl, commands) = crate::controller::test_controller();
        app.state = RunState::Running;
        app.send_agent_text("head".into(), &ctl);
        app.send_agent_text("tail".into(), &ctl);
        let _ = commands.try_recv(); // the two queue commands
        let _ = commands.try_recv();

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);

        assert!(matches!(
            commands.try_recv(),
            Ok(Cmd::Steer { text, .. }) if text == "head"
        ));
        assert_eq!(app.queued, 1, "the tail stays queued");
        assert_eq!(app.queue.rows.len(), 1);
        assert!(
            matches!(&app.queue.rows[0].blocks[..], [StagedBlock::Text(text)] if text == "tail")
        );
        assert_eq!(app.queue.steering.len(), 1, "the steer awaits settlement");
    }
    #[test]
    fn initial_default_plan_mode_does_not_add_an_off_notice() {
        let (mut app, ctl, _rx) = test_app();
        let cells_before = app.transcript.cells.len();

        app.handle(
            AppEvent::Ui(crate::events::UiEvent::PlanMode {
                session: "dsh-test".into(),
                active: false,
            }),
            &ctl,
        );

        assert_eq!(app.transcript.cells.len(), cells_before);
    }
    /// `/login` resolves in the TUI even when the agent advertises a skill of
    /// that name — skills add no `/` row, so there is no race to lose.
    #[test]
    fn login_is_a_tui_builtin_and_shadows_the_agent_skill() {
        let (mut app, ctl, _rx) = test_app();
        app.skills = vec![crate::bus::SkillInfo {
            name: "login".into(),
            description: "Save a DeepSeek API key into the harness credential store".into(),
            input_hint: None,
            source: None,
        }];
        app.input.set("/log".into());
        let candidates = app.slash_matches();
        let rows: Vec<&str> = candidates.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            rows,
            ["login", "logout"],
            "the two builtins, in table order — the skill adds no rows"
        );
        app.input.set("/login sk-test".into());
        app.submit(&ctl);
        assert!(
            !matches!(app.state, RunState::Starting),
            "the builtin is a local op, never a prompt"
        );
        assert_eq!(
            crate::credentials::stored_key(&app.cfg.home, crate::credentials::API_KEY_REF,)
                .unwrap(),
            Some("sk-test".into())
        );
    }
    #[test]
    fn login_replaces_a_previously_stored_key() {
        let (mut app, ctl, _rx) = test_app();
        app.run_slash("login", "sk-first0000001", &ctl);
        app.run_slash("login", "sk-second0002", &ctl);

        assert_eq!(
            crate::credentials::stored_key(&app.cfg.home, crate::credentials::API_KEY_REF,)
                .unwrap(),
            Some("sk-second0002".into())
        );
    }
    #[test]
    fn login_stores_the_key_and_rotates_the_running_driver() {
        let cfg = test_cfg();
        let (_tx, _rx) = std::sync::mpsc::channel::<AppEvent>();
        let (ctl, commands) = crate::controller::test_controller();
        let mut app = App::new(Theme::dark(), cfg, "dsh-test".into());
        let key = "sk-abcdefgh1234567890";

        app.run_slash("login", key, &ctl);

        // The driver gets the rotation command.
        let sent: Vec<Cmd> = std::iter::from_fn(|| commands.try_recv().ok()).collect();
        assert!(
            sent.iter().any(|cmd| matches!(
                cmd,
                crate::bus::Cmd::SetApiKey { key: Some(key) } if key == "sk-abcdefgh1234567890"
            )),
            "{sent:?}"
        );

        // The key landed in the store; the confirmation is redacted.
        assert_eq!(
            crate::credentials::stored_key(&app.cfg.home, crate::credentials::API_KEY_REF,)
                .unwrap(),
            Some("sk-abcdefgh1234567890".into())
        );
        let notices: Vec<String> = app
            .transcript
            .cells
            .iter()
            .filter_map(|cell| match &cell.kind {
                crate::transcript::CellKind::Notice { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            notices.iter().any(|text| text.contains("sk-…7890")),
            "redacted descriptor: {notices:?}"
        );
        assert!(
            !notices
                .iter()
                .any(|text| text.contains("sk-abcdefgh1234567890")),
            "the literal key must not appear in the transcript: {notices:?}"
        );
        assert_eq!(app.cfg.key_origin, Some(crate::runtime::KeyOrigin::Stored));
        assert!(app.cfg.has_credentials());
    }
    #[test]
    fn login_without_argument_reports_status_never_the_value() {
        let (mut app, ctl, _rx) = test_app();

        app.run_slash("login", "", &ctl);

        let notices: Vec<&str> = app
            .transcript
            .cells
            .iter()
            .filter_map(|cell| match &cell.kind {
                crate::transcript::CellKind::Notice { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            notices.iter().any(|text| text.contains("usage: /login")),
            "{notices:?}"
        );
    }
    /// Both twins stay local ops; the agent's same-named skills are reachable
    /// only as `/skill login` / `/skill logout`.
    #[test]
    fn logout_is_a_tui_builtin_and_shadows_the_agent_skill() {
        let (mut app, _ctl, _rx) = test_app();
        app.skills = vec![
            crate::bus::SkillInfo {
                name: "logout".into(),
                description: "sign out".into(),
                input_hint: None,
                source: None,
            },
            crate::bus::SkillInfo {
                name: "login".into(),
                description: "agent login".into(),
                input_hint: None,
                source: None,
            },
        ];
        app.input.set("/".into());
        let menu = app.slash_matches();
        assert_eq!(
            menu.len(),
            SLASH_COMMANDS.len(),
            "the bare `/` menu is the builtin table, nothing appended"
        );
        for row in &menu {
            assert!(
                SLASH_COMMANDS.iter().any(|c| c.name == row.name),
                "{} is not a builtin",
                row.name
            );
        }
        assert!(menu.iter().any(|e| e.name == "logout"));
        assert!(menu.iter().any(|e| e.name == "login"));
        // The skills did not disappear — `/skill ` still offers both.
        app.input.set("/skill ".into());
        let candidates = app.slash_matches();
        let mut catalog: Vec<&str> = candidates.iter().map(|e| e.usage.as_str()).collect();
        catalog.sort_unstable();
        assert_eq!(catalog, ["login", "logout"], "the catalog keeps them both");
    }
    #[test]
    fn logout_keeps_an_api_key_override_running() {
        let cfg = test_cfg();
        let (_tx, _rx) = std::sync::mpsc::channel::<AppEvent>();
        let (ctl, commands) = crate::controller::test_controller();
        let mut app = App::new(Theme::dark(), cfg, "dsh-test".into());
        // An older stored key loses to the launch override, so both exist.
        crate::credentials::store_key(
            &app.cfg.home,
            crate::credentials::API_KEY_REF,
            "sk-stored000001",
        )
        .unwrap();
        app.cfg.api_key = Some("sk-override0001".into());
        app.cfg.key_origin = Some(crate::runtime::KeyOrigin::Flag);

        app.run_slash("logout", "", &ctl);

        // The stored record is gone, but the run keeps its explicit override…
        assert_eq!(
            crate::credentials::stored_key(&app.cfg.home, crate::credentials::API_KEY_REF,)
                .unwrap(),
            None
        );
        assert_eq!(app.cfg.api_key, Some("sk-override0001".into()));
        assert_eq!(app.cfg.key_origin, Some(crate::runtime::KeyOrigin::Flag));
        // …and the driver is not disturbed.
        assert!(
            std::iter::from_fn(|| commands.try_recv().ok())
                .collect::<Vec<Cmd>>()
                .is_empty(),
            "no SetApiKey may reach the driver for a read-only launch override"
        );
        let notices: Vec<String> = app
            .transcript
            .cells
            .iter()
            .filter_map(|cell| match &cell.kind {
                crate::transcript::CellKind::Notice { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            notices
                .iter()
                .any(|text| text.contains("--api-key flag key keeps running")),
            "{notices:?}"
        );
    }
    #[test]
    fn logout_removes_the_stored_key_and_clears_the_live_driver() {
        let cfg = test_cfg();
        let (_tx, _rx) = std::sync::mpsc::channel::<AppEvent>();
        let (ctl, commands) = crate::controller::test_controller();
        let mut app = App::new(Theme::dark(), cfg, "dsh-test".into());
        app.run_slash("login", "sk-abcdefgh1234567890", &ctl);
        let _ = std::iter::from_fn(|| commands.try_recv().ok()).collect::<Vec<_>>();

        app.run_slash("logout", "", &ctl);

        // The stored entry is gone and the driver gets the clear command.
        assert_eq!(
            crate::credentials::stored_key(&app.cfg.home, crate::credentials::API_KEY_REF,)
                .unwrap(),
            None
        );
        let sent: Vec<Cmd> = std::iter::from_fn(|| commands.try_recv().ok()).collect();
        assert!(
            sent.iter()
                .any(|cmd| matches!(cmd, crate::bus::Cmd::SetApiKey { key: None })),
            "{sent:?}"
        );
        assert_eq!(app.cfg.api_key, None);
        assert_eq!(app.cfg.key_origin, None);
        assert!(!app.cfg.has_credentials());
    }
    #[test]
    fn logout_when_nothing_is_stored_is_a_quiet_noop() {
        let (mut app, ctl, _rx) = test_app();
        assert_eq!(app.cfg.key_origin, None);
        let cells_before = app.transcript.cells.len();

        app.run_slash("logout", "", &ctl);

        let notices: Vec<&str> = app
            .transcript
            .cells
            .iter()
            .filter_map(|cell| match &cell.kind {
                crate::transcript::CellKind::Notice { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            notices.iter().any(|text| text.contains("no stored key")),
            "{notices:?}"
        );
        assert_eq!(app.transcript.cells.len(), cells_before + 1);
    }
    #[test]
    fn no_key_onboarding_guides_the_platform_and_login() {
        let (mut app, _ctl, _rx) = test_app();
        assert!(!app.cfg.has_credentials());

        app.push_no_key_onboarding();

        let cards: Vec<&str> = app
            .transcript
            .cells
            .iter()
            .filter_map(|cell| match &cell.kind {
                crate::transcript::CellKind::MarkdownNotice { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(cards.len(), 1, "{cards:?}");
        assert!(
            cards[0].contains("platform.deepseek.com"),
            "the platform URL guides the user: {}",
            cards[0]
        );
        assert!(
            cards[0].contains("/login sk-"),
            "how to operate: {}",
            cards[0]
        );
        assert!(
            cards[0].contains("```\n/login sk-xxxxxxxx\n```"),
            "the command stands alone in a fence — the renderer frames it: {}",
            cards[0]
        );
        assert!(
            cards[0].contains("credentials.yaml"),
            "where the key lands: {}",
            cards[0]
        );

        // A key present: the same helper still renders (used by tests only),
        // but main.rs gates the call on has_credentials — covered upstream.
    }
    #[test]
    fn plan_skill_line_ships_without_a_builtin_command() {
        let (mut app, ctl, _rx) = test_app();
        app.skills = vec![crate::bus::SkillInfo {
            name: "plan".into(),
            description: "Enter plan mode".into(),
            input_hint: None,
            source: None,
        }];

        app.input.set("/plan focus on the parser".into());
        app.submit(&ctl);

        assert!(matches!(app.state, RunState::Starting));
        assert!(matches!(
            &app.transcript.cells[0].kind,
            crate::transcript::CellKind::User { text, .. }
                if text == "/plan focus on the parser"
        ));
    }
    /// The host drains the FIFO, so an idle status changes nothing on the
    /// client: the row keeps its queued look until the driver says it was
    /// claimed (or removed).
    #[test]
    fn an_idle_status_leaves_the_queue_to_the_host() {
        let (mut app, _demo, _rx) = test_app();
        let (ctl, commands) = crate::controller::test_controller();
        app.state = RunState::Running;
        app.send_agent_text("followup".into(), &ctl);
        assert_eq!(app.queued, 1);
        let _ = commands.try_recv(); // its Cmd::Queue

        app.handle(
            AppEvent::Ui(crate::events::UiEvent::SessionStatus {
                session: "dsh-test".into(),
                running: false,
            }),
            &ctl,
        );

        assert_eq!(app.queued, 1, "the view waits for the host's snapshot");
        assert!(matches!(
            app.transcript.cells.last().map(|cell| &cell.kind),
            Some(crate::transcript::CellKind::User {
                delivery: crate::transcript::Delivery::Queued,
                ..
            })
        ));
        assert!(
            commands.try_recv().is_err(),
            "the client does not dispatch what it does not own"
        );

        // The claim is what settles the echo and the row.
        let item_id = app.queue.rows[0].id;
        app.handle(AppEvent::Ctl(CtlEvent::QueueClaimed { item_id }), &ctl);
        assert_eq!(app.queued, 0);
        assert!(app.queue.rows.is_empty(), "the row left the mirror");
        assert!(matches!(
            app.transcript.cells.last().map(|cell| &cell.kind),
            Some(crate::transcript::CellKind::User {
                delivery: crate::transcript::Delivery::Delivered,
                ..
            })
        ));
    }

    /// A snapshot from the driver is the queue: unknown rows are painted, its
    /// order is followed, and a row it no longer lists loses its echo.
    #[test]
    fn the_drivers_snapshot_is_the_queue() {
        let (mut app, _demo, _rx) = test_app();
        let (ctl, _commands) = crate::controller::test_controller();
        app.state = RunState::Running;
        app.send_agent_text("mine".into(), &ctl);
        let mine = app.queue.rows[0].id;

        // Another client queued a row we have never seen.
        app.handle(
            AppEvent::Ctl(CtlEvent::Queue {
                session_id: app.session_id.clone(),
                items: vec![
                    crate::bus::QueueRow {
                        item_id: 77,
                        text: "from another client".into(),
                        parts: None,
                        steering: false,
                    },
                    crate::bus::QueueRow {
                        item_id: mine,
                        text: "mine".into(),
                        parts: None,
                        steering: false,
                    },
                ],
            }),
            &ctl,
        );

        assert_eq!(app.queued, 2);
        assert_eq!(
            app.queue.rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            [77, mine],
            "the host's order wins"
        );
        let echoes: Vec<String> = app
            .transcript
            .cells
            .iter()
            .filter_map(|cell| match &cell.kind {
                crate::transcript::CellKind::User {
                    text,
                    delivery: crate::transcript::Delivery::Queued,
                } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            echoes,
            ["mine", "from another client"],
            "the timeline keeps paint order; only the queue follows the host"
        );

        // A steering placement paints as pending, and the row leaving the
        // snapshot withdraws the echo it owned.
        app.handle(
            AppEvent::Ctl(CtlEvent::Queue {
                session_id: app.session_id.clone(),
                items: vec![crate::bus::QueueRow {
                    item_id: mine,
                    text: "mine".into(),
                    parts: None,
                    steering: true,
                }],
            }),
            &ctl,
        );
        assert_eq!(app.queued, 1);
        assert!(
            app.transcript.cells.iter().any(|cell| matches!(
                &cell.kind,
                crate::transcript::CellKind::User {
                    text,
                    delivery: crate::transcript::Delivery::Steering,
                } if text == "mine"
            )),
            "the steered row is pending"
        );
        assert!(
            !app.transcript.cells.iter().any(|cell| matches!(
                &cell.kind,
                crate::transcript::CellKind::User { text, .. } if text == "from another client"
            )),
            "a row the host dropped took its echo with it"
        );
    }

    #[test]
    fn a_queue_acknowledgement_does_not_duplicate_a_pending_steer() {
        let (mut app, _demo, _rx) = test_app();
        let (ctl, _commands) = crate::controller::test_controller();
        app.state = RunState::Running;
        app.send_agent_text("follow-up".into(), &ctl);
        let item_id = app.queue.rows[0].id;
        assert!(app.steer_queued(0, &ctl));
        app.handle(
            AppEvent::Ctl(CtlEvent::Queue {
                session_id: app.session_id.clone(),
                items: vec![crate::bus::QueueRow {
                    item_id,
                    text: "follow-up".into(),
                    parts: None,
                    steering: false,
                }],
            }),
            &ctl,
        );
        assert_eq!(app.queued, 0);
        app.handle(
            AppEvent::Ctl(CtlEvent::SteerSettled {
                message_id: item_id,
                deferred: false,
            }),
            &ctl,
        );
        app.handle(AppEvent::Ctl(CtlEvent::QueueClaimed { item_id }), &ctl);
        app.handle(
            AppEvent::Ctl(CtlEvent::Queue {
                session_id: app.session_id.clone(),
                items: vec![],
            }),
            &ctl,
        );
        let echoes: Vec<_> = app
            .transcript
            .cells
            .iter()
            .filter_map(|cell| match &cell.kind {
                crate::transcript::CellKind::User { text, delivery } => {
                    Some((text.as_str(), *delivery))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            echoes,
            [("follow-up", crate::transcript::Delivery::Delivered)]
        );
    }

    /// A dead runtime's queue is withdrawn one echo at a time: the flattened
    /// multi-prompt set is not one contiguous run, and a single pass would
    /// delete the unrelated cell between two echoes.
    #[test]
    fn runtime_exit_withdraws_each_queued_echo() {
        let (mut app, _demo, _rx) = test_app();
        let (ctl, _commands) = crate::controller::test_controller();
        app.state = RunState::Running;
        app.send_agent_text("first".into(), &ctl);
        app.transcript
            .push_notice(NoticeLevel::Info, "between".into());
        app.send_agent_text("second".into(), &ctl);

        app.handle(AppEvent::RuntimeExited(Some(1)), &ctl);

        assert!(app.queue.rows.is_empty());
        assert!(
            app.transcript.cells.iter().any(|cell| matches!(
                &cell.kind,
                crate::transcript::CellKind::Notice { text, .. } if text == "between"
            )),
            "the cell between the echoes survives"
        );
        assert!(
            !app.transcript.cells.iter().any(|cell| matches!(
                &cell.kind,
                crate::transcript::CellKind::User {
                    delivery: crate::transcript::Delivery::Queued,
                    ..
                }
            )),
            "no queued echo is left behind"
        );
    }
    /// `/skill <name> [args]` ships the plain `/<name> [args]` line the agent
    /// expands — including for a name a builtin shadows, which is the whole
    /// point of the two-word form.
    #[test]
    fn skill_invocation_resolves_the_name_before_shipping() {
        let (mut app, _ctl, _rx) = test_app();
        let (ctl, commands) = crate::controller::test_controller();
        app.skills = vec![
            crate::bus::SkillInfo {
                name: "deploy".into(),
                description: "ship it".into(),
                input_hint: None,
                source: None,
            },
            crate::bus::SkillInfo {
                name: "plan".into(),
                description: "plan work".into(),
                input_hint: None,
                source: None,
            },
        ];
        app.run_slash("skill", "deploy prod", &ctl);
        assert!(
            matches!(app.state, RunState::Starting),
            "the skill line leaves as a prompt"
        );
        let sent: Vec<Cmd> = std::iter::from_fn(|| commands.try_recv().ok()).collect();
        assert!(
            matches!(&sent[..], [Cmd::Prompt { text, .. }] if text == "/deploy prod"),
            "{sent:?}"
        );
        assert!(
            app.transcript.cells.iter().any(|cell| matches!(
                &cell.kind,
                crate::transcript::CellKind::User { text, .. } if text == "/deploy prod"
            )),
            "the shipped line is what the transcript shows"
        );

        // The two-word form runs a named skill too. The first send marked the
        // app busy, so settle it back to idle first.
        app.state = RunState::Idle;
        app.prompt_pending = false;
        app.run_slash("skill", "plan on", &ctl);
        let sent: Vec<Cmd> = std::iter::from_fn(|| commands.try_recv().ok()).collect();
        assert!(
            matches!(&sent[..], [Cmd::Prompt { text, .. }] if text == "/plan on"),
            "{sent:?}"
        );

        // No argument at all is the listing, not an error.
        let (mut app, _ctl, _rx) = test_app();
        let (ctl, _commands) = crate::controller::test_controller();
        app.run_slash("skill", "", &ctl);
        assert!(app.view_overlay.is_some(), "an empty name lists instead");
    }
    /// The menu never rows a skill, but the line still reaches the host: a
    /// hand-typed `/name` ships as a prompt and the agent injects the body.
    #[test]
    fn skill_line_ships_as_prompt_not_unknown_command() {
        let (mut app, ctl, _rx) = test_app();
        app.skills = vec![crate::bus::SkillInfo {
            name: "commit-helper".into(),
            description: "draft a commit".into(),
            input_hint: None,
            source: None,
        }];
        app.input.set("/commit-helper for the last change".into());
        assert!(
            app.slash_matches().is_empty(),
            "no completer row — the skill is not a command"
        );
        app.submit(&ctl);
        assert!(
            matches!(app.state, RunState::Starting),
            "skill line starts a turn"
        );
        assert!(app.input.is_empty());
    }
    /// Skills are `/skill`'s business only: the `/` menu lists builtins and
    /// nothing else, even when the catalog holds a name no builtin claims.
    #[test]
    fn skills_stay_out_of_the_slash_menu() {
        let (mut app, _ctl, _rx) = test_app();
        app.skills = vec![
            crate::bus::SkillInfo {
                name: "commit-helper".into(),
                description: "draft a commit".into(),
                input_hint: None,
                source: None,
            },
            crate::bus::SkillInfo {
                name: "help".into(),
                description: "shadowed by builtin".into(),
                input_hint: None,
                source: None,
            },
        ];
        app.input.set("/".into());
        let menu = app.slash_matches();
        assert_eq!(
            menu.len(),
            SLASH_COMMANDS.len(),
            "the bare `/` menu is the builtin list, unmerged"
        );
        assert!(
            !menu.iter().any(|e| e.name == "commit-helper"),
            "a skill never becomes a `/` row"
        );
        // Not even as a prefix: `/commit` matches no builtin, so the menu is
        // empty and the line is left to ship as a skill prompt instead.
        app.input.set("/commit".into());
        assert!(app.slash_matches().is_empty());
        // The catalog is one command away.
        app.input.set("/skill ".into());
        assert_eq!(app.slash_matches().len(), 2, "both skills are candidates");
    }
    /// `/skill ` lists the catalog as argument candidates, filtered by what is
    /// typed, with the hint and the description on the row.
    #[test]
    fn slash_skill_offers_the_catalog_as_candidates() {
        let (mut app, _ctl, _rx) = test_app();
        let (ctl, commands) = crate::controller::test_controller();
        app.skills = vec![
            crate::bus::SkillInfo {
                name: "audit".into(),
                description: "审核研究报告".into(),
                input_hint: Some("jp:{code}".into()),
                source: None,
            },
            crate::bus::SkillInfo {
                name: "triage".into(),
                description: "sort the inbox".into(),
                input_hint: None,
                source: None,
            },
        ];

        app.input.set("/skill ".into());
        let menu = app.slash_matches();
        assert_eq!(menu.len(), 2, "every skill is a candidate");
        assert_eq!(menu[0].name, "skill", "the row belongs to the builtin");
        assert_eq!(menu[0].usage, "audit jp:{code}", "the hint rides the row");
        assert_eq!(menu[0].desc, "审核研究报告");
        assert_eq!(menu[0].completion.as_deref(), Some("/skill audit"));
        // The band above the composer is what the user asked to see. (The CJK
        // description renders glyph-spaced and clipped, so the ASCII rows are
        // what a frame assertion can rely on.)
        let frame = crate::ui::dump_frame(&mut app, 100, 40);
        assert!(frame.contains("audit jp:{code}"), "{frame}");
        assert!(frame.contains("sort the inbox"), "{frame}");

        app.input.set("/skill tr".into());
        let menu = app.slash_matches();
        assert_eq!(menu.len(), 1, "the typed prefix filters");
        assert_eq!(menu[0].usage, "triage");

        // A skill that takes no arguments runs on the pick.
        app.accept_slash(&menu[0].clone(), &ctl);
        let sent: Vec<Cmd> = std::iter::from_fn(|| commands.try_recv().ok()).collect();
        assert!(
            matches!(&sent[..], [Cmd::Prompt { text, .. }] if text == "/triage"),
            "{sent:?}"
        );

        // One that declares a placeholder completes and waits instead.
        app.prompt_pending = false;
        app.state = RunState::Idle;
        app.input.set("/skill au".into());
        let menu = app.slash_matches();
        app.accept_slash(&menu[0].clone(), &ctl);
        assert_eq!(
            app.input.buf(),
            "/skill audit ",
            "the argument is the user's to type"
        );
        assert!(commands.try_recv().is_err(), "nothing was sent yet");
    }
    #[test]
    fn staged_images_send_together_with_token_free_caption() {
        let (mut app, ctl, _rx) = test_app();
        app.stage_image(
            "clipboard.png".into(),
            "clipboard".into(),
            "image/png".into(),
            vec![0u8; 8],
            String::new(),
        );
        app.stage_image(
            "shot-2.png".into(),
            "clipboard".into(),
            "image/png".into(),
            vec![1u8; 8],
            String::new(),
        );
        app.input.insert_str("look");
        app.submit(&ctl);
        assert!(app.pending_images.is_empty(), "tray cleared after send");
        assert!(app.input.is_empty());
        assert!(
            matches!(app.state, RunState::Starting),
            "sending starts the turn"
        );
    }

    #[test]
    fn a_pure_image_is_sent_as_image_blocks() {
        let (mut app, _, _) = test_app();
        let (ctl, commands) = crate::controller::test_controller();
        app.stage_image(
            "red.png".into(),
            "clipboard".into(),
            "image/png".into(),
            b"png bytes".to_vec(),
            String::new(),
        );
        app.submit(&ctl);
        let crate::bus::Cmd::PromptParts { blocks, .. } = commands.try_recv().unwrap() else {
            panic!("image prompt was not sent with its payload")
        };
        assert!(
            matches!(&blocks[0], crate::bus::PromptBlock::Image(image) if image.media_type == "image/png" && !image.data.is_empty())
        );
        assert!(commands.try_recv().is_err(), "image prompt sent only once");
        assert!(app.queue.rows.is_empty(), "idle prompt has no queue echo");
        assert_eq!(
            app.transcript
                .cells
                .iter()
                .filter(|cell| matches!(&cell.kind, crate::transcript::CellKind::Image { .. }))
                .count(),
            1,
            "idle image has one transcript row"
        );
    }

    #[test]
    fn removing_a_queued_image_updates_the_host_blocks() {
        let (mut app, _, _) = test_app();
        let (ctl, commands) = crate::controller::test_controller();
        app.state = RunState::Running;
        app.stage_image(
            "red.png".into(),
            "clipboard".into(),
            "image/png".into(),
            b"png bytes".to_vec(),
            String::new(),
        );
        app.input.insert_str("look");
        app.submit(&ctl);
        assert!(matches!(
            commands.try_recv().unwrap(),
            Cmd::QueueParts { .. }
        ));
        let id = app.queue.rows[0].id;
        app.begin_queue_edit(&id.to_string(), &ctl);
        app.pending_images.clear();
        app.input.set("text only".into());
        app.save_queue_edit(&ctl);
        assert!(matches!(
            commands.try_recv().unwrap(),
            Cmd::UpdateQueue {
                action: crate::bus::QueueAction::EditParts { blocks, .. },
                ..
            } if matches!(blocks.as_slice(), [crate::bus::PromptBlock::Text(text)] if text == "text only")
        ));
    }

    #[test]
    fn fold_queue_remaps_surviving_and_withdrawn_cells_accurately() {
        let (mut app, _, _) = test_app();
        let (ctl, _commands) = crate::controller::test_controller();
        app.state = RunState::Running;
        for text in ["first", "second", "third"] {
            app.input.set(text.into());
            app.submit(&ctl);
        }
        assert_eq!(app.queue.rows.len(), 3);
        let third_id = app.queue.rows[2].id;
        // Host snapshot drops both "first" and "second", keeping only "third".
        app.fold_queue(vec![crate::bus::QueueRow {
            item_id: third_id,
            text: "third".into(),
            parts: None,
            steering: false,
        }]);
        assert_eq!(app.queue.rows.len(), 1);
        assert_eq!(app.queue.rows[0].id, third_id);
        let cells = &app.queue.rows[0].cells;
        assert_eq!(cells.len(), 1);
        let cell = &app.transcript.cells[cells[0]];
        assert!(
            matches!(&cell.kind, crate::transcript::CellKind::User { text, .. } if text == "third"),
            "surviving queued row must point to 'third', got {:?}",
            cell.kind
        );
        let user_texts: Vec<&str> = app
            .transcript
            .cells
            .iter()
            .filter_map(|c| match &c.kind {
                crate::transcript::CellKind::User { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(user_texts, vec!["third"]);
    }

    #[test]
    fn slash_clear_drops_stale_queue_cell_indices() {
        let (mut app, _, _) = test_app();
        let (ctl, _commands) = crate::controller::test_controller();
        app.state = RunState::Running;
        app.input.set("queued one".into());
        app.submit(&ctl);
        assert!(!app.queue.rows[0].cells.is_empty());
        app.prompt_jump_cell = Some(0);

        app.run_slash("clear", "", &ctl);
        assert!(
            app.queue.rows[0].cells.is_empty(),
            "/clear must drop stale transcript cell indices on queued rows"
        );
        assert!(app.prompt_jump_cell.is_none());
    }

    #[test]
    fn send_now_during_queue_edit_saves_in_place_without_duplicating() {
        let (mut app, _, _) = test_app();
        let (ctl, commands) = crate::controller::test_controller();
        app.state = RunState::Running;
        app.input.set("original".into());
        app.submit(&ctl);
        let _ = commands.try_recv().unwrap();
        let id = app.queue.rows[0].id;
        app.begin_queue_edit(&id.to_string(), &ctl);
        app.input.set("edited text".into());

        app.dispatch(crate::input::Action::SendNow, &ctl);
        assert!(
            app.queue.edit.is_none(),
            "SendNow should exit queue edit mode"
        );
        assert_eq!(
            app.queue.rows.len(),
            1,
            "SendNow must not add a duplicate queued row"
        );
        assert!(matches!(
            commands.try_recv().unwrap(),
            Cmd::UpdateQueue {
                item_id,
                action: crate::bus::QueueAction::Edit(ref text),
                ..
            } if item_id == id && text == "edited text"
        ));
    }

    #[test]
    fn login_key_is_redacted_in_composer_history() {
        let (mut app, _, _) = test_app();
        let (ctl, _commands) = crate::controller::test_controller();
        app.input.set("/login sk-super-secret-value".into());
        app.submit(&ctl);
        assert!(
            app.input
                .history
                .iter()
                .all(|entry| !entry.contains("sk-super-secret-value")),
            "plaintext API key must never be stored in composer history: {:?}",
            app.input.history
        );
        assert_eq!(app.input.history.last().map(String::as_str), Some("/login"));
    }

    #[test]
    fn queue_edit_ctrl_d_confirm_disarms_on_subsequent_edit_and_enter_saves() {
        let (mut app, _, _) = test_app();
        let (ctl, commands) = crate::controller::test_controller();
        app.state = RunState::Running;
        app.input.set("keep me".into());
        app.submit(&ctl);
        let _ = commands.try_recv().unwrap();
        let id = app.queue.rows[0].id;
        app.begin_queue_edit(&id.to_string(), &ctl);

        // First Ctrl+D arms delete_confirm.
        app.handle_key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
            &ctl,
        );
        assert!(app.queue.edit.as_ref().unwrap().delete_confirm);

        // Typing disarms delete_confirm, and Enter saves rather than deleting.
        app.handle_key(KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE), &ctl);
        assert!(!app.queue.edit.as_ref().unwrap().delete_confirm);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);
        assert_eq!(app.queue.rows.len(), 1);
        assert!(matches!(
            commands.try_recv().unwrap(),
            Cmd::UpdateQueue {
                action: crate::bus::QueueAction::Edit(_),
                ..
            }
        ));
    }
    #[test]
    fn submit_echoes_interleaved_transcript_not_caption_then_images() {
        let (mut app, ctl, _rx) = test_app();
        app.stage_image(
            "a.png".into(),
            "/tmp/a.png".into(),
            "image/png".into(),
            vec![0u8; 4],
            String::new(),
        );
        app.stage_image(
            "b.png".into(),
            "/tmp/b.png".into(),
            "image/png".into(),
            vec![1u8; 4],
            String::new(),
        );
        app.input.set("see [image 1] then [image 2] done".into());
        app.submit(&ctl);
        let kinds: Vec<String> = app
            .transcript
            .cells
            .iter()
            .map(|c| match &c.kind {
                crate::transcript::CellKind::User { text, .. } => format!("text:{text}"),
                crate::transcript::CellKind::Image { name, caption, .. } => {
                    format!("image:{name}:{caption}")
                }
                _ => "other".into(),
            })
            .collect();
        assert_eq!(
            kinds,
            [
                "text:see",
                "image:a.png:",
                "text: then ",
                "image:b.png:",
                "text:done"
            ]
        );
    }
    #[test]
    fn tab_completes_a_slash_argument_without_running_it() {
        let (mut app, _demo_ctl, _rx) = test_app();
        let (ctl, commands) = crate::controller::test_controller();
        app.input.set("/lang e".into());

        let menu = app.slash_matches();
        assert_eq!(
            menu.iter()
                .map(|entry| entry.usage.as_str())
                .collect::<Vec<_>>(),
            ["en"]
        );

        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &ctl);
        assert_eq!(app.input.buf(), "/lang en");
        assert!(matches!(
            commands.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
    }
    /// An unknown name is caught client-side: shipping `/nope` would just ask
    /// the model about a slash command.
    #[test]
    fn unknown_skill_names_warn_without_shipping() {
        let (mut app, _ctl, _rx) = test_app();
        let (ctl, commands) = crate::controller::test_controller();
        app.skills = vec![crate::bus::SkillInfo {
            name: "deploy".into(),
            description: "ship it".into(),
            input_hint: None,
            source: None,
        }];
        app.run_slash("skill", "nope now", &ctl);
        assert!(commands.try_recv().is_err(), "nothing is sent");
        assert!(matches!(app.state, RunState::Idle));
        assert!(
            app.transcript.cells.iter().any(|cell| matches!(
                &cell.kind,
                crate::transcript::CellKind::Notice { text, .. }
                    if text.contains("unknown skill nope")
            )),
            "the miss is named"
        );
    }
}

#[cfg(test)]
mod palette_tests {
    use super::*;
    use crate::theme::DEEPSEEK_450;
    use ratatui::style::Color;
    use std::sync::mpsc::Receiver;

    fn fresh_root() -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "dsh-tui-palette-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed),
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir.to_string_lossy().into_owned()
    }

    fn test_app() -> (App, Controller, Receiver<AppEvent>) {
        let cfg = RuntimeConfig {
            messages: Default::default(),
            web: Default::default(),
            workspace: "/tmp".into(),
            home: fresh_root(),
            sessions_root: fresh_root(),
            provider: "deepseek-official".into(),
            model: "deepseek-v4-flash".into(),
            max_tokens: None,
            base_url: None,
            api_key: None,
            key_origin: None,
        };
        let (_tx, rx) = std::sync::mpsc::channel::<AppEvent>();
        let (ctl, _commands) = crate::controller::test_controller();
        let mut app = App::new(Theme::dark(), cfg, "dsh-test".into());
        app.locale = crate::locale::Locale::En;
        (app, ctl, rx)
    }

    /// A fresh install opens on One, dark. The built-in DeepSeek pack is not
    /// gone — it is a row of the gallery, not the starting point.
    #[test]
    fn starts_on_the_one_pack() {
        let (app, _ctl, _rx) = test_app();
        assert_eq!(app.active_palette_id, "one");
        assert_eq!(app.theme.mode, crate::theme::Mode::Dark);
        assert_eq!(app.theme.brand, pack_brand(&app, "one"));
        assert_eq!(
            pack_brand(&app, "default"),
            DEEPSEEK_450,
            "the built-in pack still paints DeepSeek blue"
        );
    }

    #[test]
    fn slash_theme_dark_light_stay_in_active_pack() {
        let (mut app, ctl, _rx) = test_app();
        let pack = crate::theme::PalettePack::from_json(
            &serde_json::from_str::<serde_json::Value>(include_str!("palettes/one.json")).unwrap(),
        )
        .expect("one pack");
        app.palettes.push(pack);
        app.run_slash("theme", "one", &ctl);
        app.run_slash("theme", "light", &ctl);
        assert_eq!(app.active_palette_id, "one");
        assert_eq!(app.theme.mode, crate::theme::Mode::Light);
        assert_eq!(app.theme.brand, Color::Rgb(47, 90, 243));
        app.run_slash("theme", "dark", &ctl);
        assert_eq!(app.theme.mode, crate::theme::Mode::Dark);
        assert_eq!(app.theme.brand, Color::Rgb(97, 175, 239));
    }

    #[test]
    fn slash_theme_usage_mentions_pack_ids() {
        let theme = SLASH_COMMANDS.iter().find(|c| c.name == "theme").unwrap();
        assert!(
            theme.usage.contains("id"),
            "usage should mention pack ids, got {}",
            theme.usage
        );
    }

    /// The brand a gallery pack paints in `mode` — the value live previews and
    /// commits must land on.
    fn pack_brand_in(app: &App, id: &str, mode: crate::theme::Mode) -> Color {
        app.palettes
            .iter()
            .find(|pack| pack.id == id)
            .unwrap_or_else(|| panic!("pack {id}"))
            .theme(mode)
            .brand
    }

    fn pack_brand(app: &App, id: &str) -> Color {
        pack_brand_in(app, id, crate::theme::Mode::Dark)
    }

    fn key(app: &mut App, ctl: &Controller, code: KeyCode) {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE), ctl);
    }

    /// Walk the open theme dialog's highlight onto `id`'s row, ↓ one row at a
    /// time so the tests do not depend on where the gallery puts it.
    fn highlight_pack(app: &mut App, ctl: &Controller, id: &str) {
        let highlighted = |app: &App| {
            app.picker
                .as_ref()
                .and_then(|picker| picker.items.get(picker.sel))
                .map(|item| item.id.clone())
        };
        for _ in 0..app.palettes.len() {
            if highlighted(app).as_deref() == Some(id) {
                return;
            }
            key(app, ctl, KeyCode::Down);
        }
        panic!("the dialog never reached {id}");
    }

    fn wheel(app: &mut App, ctl: &Controller, kind: MouseEventKind) {
        app.handle(
            AppEvent::Term(Event::Mouse(MouseEvent {
                kind,
                column: 40,
                row: 10,
                modifiers: KeyModifiers::NONE,
            })),
            ctl,
        );
    }

    /// The theme dialog lives on its highlight: arrows paint the row under it
    /// immediately, but only Enter commits — the committed pack and
    /// `settings.json` wait for the confirmation.
    #[test]
    fn theme_dialog_arrows_preview_and_only_enter_commits() {
        let (mut app, ctl, _rx) = test_app();
        let one = pack_brand(&app, "one");
        let ayu = pack_brand(&app, "ayu");
        assert_ne!(ayu, one, "the test pack must differ from the committed one");
        app.run_slash("theme", "", &ctl);
        {
            let picker = app.picker.as_ref().expect("the dialog opens");
            assert_eq!(
                picker.items[picker.sel].id, app.active_palette_id,
                "the committed row opens highlighted"
            );
        }

        // ↓ onto ayu: the painter follows right away, the committed pack does
        // not.
        highlight_pack(&mut app, &ctl, "ayu");
        assert_eq!(app.theme.brand, ayu);
        assert_eq!(app.active_palette_id, "one", "arrows only preview");
        assert!(app.picker.is_some(), "preview must keep browsing open");
        assert_eq!(app.theme_preview.as_deref(), Some("ayu"));

        // Back onto the committed row → the preview is gone.
        highlight_pack(&mut app, &ctl, "one");
        assert_eq!(app.theme.brand, one);
        assert!(app.theme_preview.is_none());

        // Onto ayu once more, then Enter confirms: the dialog closes, ayu
        // commits.
        highlight_pack(&mut app, &ctl, "ayu");
        assert_eq!(app.theme.brand, ayu);
        assert_eq!(app.active_palette_id, "one", "still only previewed");
        key(&mut app, &ctl, KeyCode::Enter);
        assert!(app.picker.is_none());
        assert_eq!(app.active_palette_id, "ayu");
        assert_eq!(app.theme.brand, ayu);
        assert!(app.theme_preview.is_none(), "the commit clears the preview");
    }

    /// Esc and the wheel follow the same rule: the wheel previews, Esc closes
    /// the dialog and the committed pack comes back — nothing sticks.
    #[test]
    fn theme_dialog_esc_and_wheel_revert_to_the_committed_pack() {
        let (mut app, ctl, _rx) = test_app();
        let one = pack_brand(&app, "one");
        let ayu = pack_brand(&app, "ayu");
        app.run_slash("theme", "", &ctl);

        wheel(&mut app, &ctl, MouseEventKind::ScrollDown);
        assert_ne!(app.theme.brand, one, "one notch previews the next row");
        assert!(app.picker.is_some(), "the wheel keeps the dialog open");
        wheel(&mut app, &ctl, MouseEventKind::ScrollUp);
        assert_eq!(app.theme.brand, one, "back on the committed row");

        highlight_pack(&mut app, &ctl, "ayu");
        assert_eq!(app.theme.brand, ayu);
        key(&mut app, &ctl, KeyCode::Esc);
        assert!(app.picker.is_none());
        assert_eq!(app.active_palette_id, "one");
        assert_eq!(
            app.theme.brand, one,
            "Esc must revert the preview — arrows never confirm"
        );
    }

    /// A preview must never reach `settings.json`; the Enter that follows it
    /// must.
    #[test]
    fn theme_preview_paints_without_persisting() {
        let (mut app, ctl, _rx) = test_app();
        let path = App::locale_settings_path(&app.cfg);
        let ayu = pack_brand(&app, "ayu");
        app.run_slash("theme", "", &ctl);

        highlight_pack(&mut app, &ctl, "ayu");
        assert_eq!(app.theme.brand, ayu);
        let saved = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(
            !saved.contains("ayu"),
            "a preview must not land in settings.json, got {saved}"
        );

        key(&mut app, &ctl, KeyCode::Enter);
        let saved = std::fs::read_to_string(&path).expect("enter persists the pack");
        assert!(
            saved.contains("\"palette\": \"ayu\""),
            "the commit persists the pack, got {saved}"
        );
    }

    /// ctrl+t inside the dialog (the title advertises it) flips the mode of
    /// the *previewed* pack and keeps browsing.
    #[test]
    fn theme_dialog_ctrl_t_toggles_the_previewed_pack() {
        let (mut app, ctl, _rx) = test_app();
        let one = pack_brand(&app, "one");
        let ayu_dark = pack_brand(&app, "ayu");
        let ayu_light = pack_brand_in(&app, "ayu", crate::theme::Mode::Light);
        assert_ne!(ayu_dark, ayu_light, "the test pack must differ per mode");
        app.run_slash("theme", "", &ctl);
        highlight_pack(&mut app, &ctl, "ayu");

        app.handle_key(
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
            &ctl,
        );
        assert_eq!(app.theme.mode, crate::theme::Mode::Light);
        assert_eq!(app.theme.brand, ayu_light, "the toggle stays in-pack");
        assert_eq!(app.active_palette_id, "one", "still only previewed");
        assert!(app.picker.is_some(), "ctrl+t must not close the dialog");

        // Esc drops the preview back to the committed pack — in the mode the
        // toggle left behind.
        key(&mut app, &ctl, KeyCode::Esc);
        assert_eq!(app.theme.mode, crate::theme::Mode::Light);
        assert_eq!(
            app.theme.brand,
            pack_brand_in(&app, "one", crate::theme::Mode::Light),
            "One light, not ayu"
        );
        assert_ne!(app.theme.brand, one, "…in the mode, not the old one");
    }

    /// The `/theme ` candidate popup previews the palette under its
    /// highlight and reverts when the popup closes — arrows never confirm.
    #[test]
    fn slash_theme_popup_previews_and_reverts_without_enter() {
        let (mut app, ctl, _rx) = test_app();
        let one = pack_brand(&app, "one");
        let ayu = pack_brand(&app, "ayu");
        app.input.set("/theme ".into());

        // Rows: dark · light · default · ayu …
        key(&mut app, &ctl, KeyCode::Down);
        assert_eq!(app.theme.brand, one, "the `light` row previews nothing");
        key(&mut app, &ctl, KeyCode::Down);
        assert_eq!(
            app.theme.brand, DEEPSEEK_450,
            "the `default` row previews the built-in pack"
        );
        key(&mut app, &ctl, KeyCode::Down);
        assert_eq!(app.theme.brand, ayu, "the ayu row previews it");
        assert_eq!(app.active_palette_id, "one", "arrows only preview");
        assert_eq!(app.input.buf(), "/theme ", "the draft survives the preview");

        // Esc dismisses the popup and reverts with it.
        key(&mut app, &ctl, KeyCode::Esc);
        assert!(app.input.is_empty());
        assert_eq!(app.theme.brand, one, "Esc reverts the popup preview");
    }

    /// Enter on the highlighted row is the confirmation there too.
    #[test]
    fn slash_theme_popup_enter_commits_the_previewed_pack() {
        let (mut app, ctl, _rx) = test_app();
        let ayu = pack_brand(&app, "ayu");
        app.input.set("/theme ".into());
        for _ in 0..3 {
            key(&mut app, &ctl, KeyCode::Down);
        }
        assert_eq!(app.theme.brand, ayu);
        assert_eq!(app.active_palette_id, "one");

        key(&mut app, &ctl, KeyCode::Enter);
        assert_eq!(app.active_palette_id, "ayu");
        assert_eq!(app.theme.brand, ayu);
        assert!(
            app.input.is_empty(),
            "Enter runs the command and clears the draft"
        );
        assert!(app.theme_preview.is_none());
    }
}

#[cfg(test)]
mod right_slot_tests {
    use super::*;
    use std::sync::mpsc::Receiver;

    fn test_app() -> (App, Controller, Receiver<AppEvent>) {
        let cfg = RuntimeConfig {
            messages: Default::default(),
            web: Default::default(),
            workspace: "/tmp".into(),
            home: std::env::temp_dir()
                .join(format!("abylab-right-slot-{}", std::process::id()))
                .to_string_lossy()
                .into_owned(),
            sessions_root: std::env::temp_dir()
                .join(format!("abylab-right-slot-sessions-{}", std::process::id()))
                .to_string_lossy()
                .into_owned(),
            provider: "deepseek-official".into(),
            model: "deepseek-v4-flash".into(),
            max_tokens: None,
            base_url: None,
            api_key: None,
            key_origin: None,
        };
        let (_tx, rx) = std::sync::mpsc::channel::<AppEvent>();
        let (ctl, _commands) = crate::controller::test_controller();
        let mut app = App::new(Theme::dark(), cfg, "dsh-test".into());
        app.locale = crate::locale::Locale::En;
        (app, ctl, rx)
    }

    #[test]
    fn status_slash_opens_a_modal_with_state_and_the_usage_counters() {
        let (mut app, ctl, _rx) = test_app();
        app.locale = Locale::En;
        app.modes.effort = Some("high".into());
        app.session_title = Some("fix the login flow".into());
        // The counter rows the composer dock used to paint: the modal renders
        // them from the transcript accumulator instead.
        app.transcript.usage.input = 1834;
        app.transcript.usage.output = 412;
        app.transcript.usage.cached = 1200;
        app.transcript.stats.turns = 3;
        app.transcript.stats.steps = 47;
        app.transcript.stats.turn_millis = 135_000;
        app.transcript.stats.tool_millis = 8_000;
        app.transcript.stats.ttft_total_millis = 4_500;
        app.transcript.stats.ttft_count = 3;
        let cells_before = app.transcript.cells.len();

        app.run_slash("status", "", &ctl);

        assert_eq!(
            app.transcript.cells.len(),
            cells_before,
            "/status is chrome and must not enter the conversation timeline"
        );
        let overlay = app
            .view_overlay
            .as_ref()
            .expect("/status modal should open");
        assert_eq!(overlay.title, "Status");
        let crate::slots::TuiNode::Markdown { text, .. } = &overlay.nodes[0] else {
            panic!("/status should render markdown, got {:?}", overlay.nodes[0]);
        };
        // The border names the card, so the body carries bullets only.
        assert!(!text.contains("## status"), "{text}");
        assert!(text.contains("- state · "), "{text}");
        // The session row carries the live title, and the credential source
        // (env vs stored vs none) landed here when `/session` retired.
        assert!(
            text.contains("- session · dsh-test · fix the login flow"),
            "{text}"
        );
        assert!(
            text.contains("- credentials · no api key — /login <apikey> stores one"),
            "{text}"
        );
        assert!(text.contains("- model · deepseek-v4-flash"), "{text}");
        assert!(text.contains("- effort · high"), "{text}");
        assert!(text.contains("- permission · "), "{text}");
        assert!(text.contains("- plan · "), "{text}");
        // Tokens, turns/steps, timing and TTFT ride the same card.
        assert!(text.contains("- tokens · ↑1.8K ↓412 · cache 65%"), "{text}");
        assert!(text.contains("- turns · 3 · steps · 47"), "{text}");
        assert!(text.contains("- LLM · 2m7s · tool · 8.0s"), "{text}");
        assert!(text.contains("- TTFT avg · 1.5s"), "{text}");

        // The card is drawn over the chat and esc closes it.
        let frame = crate::ui::dump_frame(&mut app, 100, 30);
        assert!(
            frame.contains("Status · ↑↓/wheel scroll"),
            "modal:\n{frame}"
        );
        assert!(frame.contains("tokens · ↑1.8K ↓412"), "counters:\n{frame}");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &ctl);
        assert!(app.view_overlay.is_none(), "esc closes the modal");
    }

    /// A zero-data session still lists the counters as zeros (no dropped
    /// row) while an unsampled TTFT stays out of the card — and the modal is
    /// localized like the rest of the built-in chrome.
    #[test]
    fn status_slash_keeps_the_counter_row_for_a_fresh_session() {
        let (mut app, ctl, _rx) = test_app();
        app.locale = Locale::Zh;

        app.run_slash("status", "", &ctl);

        let overlay = app
            .view_overlay
            .as_ref()
            .expect("/status modal should open");
        assert_eq!(overlay.title, "状态");
        let crate::slots::TuiNode::Markdown { text, .. } = &overlay.nodes[0] else {
            panic!("/status should render markdown, got {:?}", overlay.nodes[0]);
        };
        assert!(text.contains("- state · 空闲"), "{text}");
        assert!(text.contains("- tokens · ↑0 ↓0 · cache 0%"), "{text}");
        assert!(text.contains("- turns · 0 · steps · 0"), "{text}");
        assert!(text.contains("- LLM · 0.0s · tool · 0.0s"), "{text}");
        assert!(!text.contains("- TTFT avg ·"), "{text}");
    }

    /// The `/` menu lists `/status` (it was dispatch-only) with its localized
    /// description.
    #[test]
    fn slash_menu_offers_the_status_dialog() {
        let (mut app, _ctl, _rx) = test_app();
        app.input.set("/status".into());

        let matches = app.slash_matches();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].name, "status");
        assert_eq!(matches[0].usage, "/status");
        assert_eq!(
            matches[0].desc,
            "run state, model and the live usage counters"
        );

        app.locale = crate::locale::Locale::Zh;
        assert_eq!(app.slash_matches()[0].desc, "状态、模型和实时用量统计");
    }

    /// A new session opens on an empty timeline: the usage hint it used to
    /// greet with is gone (`/keys` and `/help` carry those lines), so the first
    /// cell of a session the user opens is the prompt they type.
    #[test]
    fn a_new_session_opens_on_an_empty_timeline() {
        let (mut app, ctl, _rx) = test_app();
        app.transcript.push_user(
            "a previous prompt".into(),
            crate::transcript::Delivery::Delivered,
        );
        let bind = |app: &mut App, ctl: &Controller, session_id: &str| {
            app.handle(
                AppEvent::Ctl(CtlEvent::SessionBound {
                    session_id: session_id.into(),
                    notice: None,
                    model: None,
                    effort: None,
                }),
                ctl,
            );
        };

        app.run_slash("new", "", &ctl);
        bind(&mut app, &ctl, "first-new");
        assert!(
            app.transcript.cells.is_empty(),
            "nothing greets a new session: {:?}",
            app.transcript.cells.first().map(|cell| &cell.kind)
        );

        // The next `/new` is just as silent: no rotation, no counter.
        app.run_slash("new", "", &ctl);
        bind(&mut app, &ctl, "second-new");
        assert!(app.transcript.cells.is_empty());
    }
}

#[cfg(test)]
mod at_menu_tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::sync::mpsc::Receiver;

    fn fresh_root() -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "abylab-at-menu-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed),
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir.to_string_lossy().into_owned()
    }

    fn test_cfg() -> RuntimeConfig {
        RuntimeConfig {
            messages: Default::default(),
            web: Default::default(),
            workspace: "/tmp".into(),
            home: fresh_root(),
            sessions_root: fresh_root(),
            provider: "deepseek-official".into(),
            model: "deepseek-v4-flash".into(),
            max_tokens: None,
            base_url: None,
            api_key: None,
            key_origin: None,
        }
    }

    fn test_app() -> (App, Controller, Receiver<AppEvent>) {
        test_app_in("/tmp")
    }

    /// Same app, but rooted at a fixture workspace (the browser lists real
    /// directories, so the `@` tests need a real tree).
    fn test_app_in(workspace: &str) -> (App, Controller, Receiver<AppEvent>) {
        let cfg = RuntimeConfig {
            workspace: workspace.into(),
            ..test_cfg()
        };
        let (_tx, rx) = std::sync::mpsc::channel::<AppEvent>();
        let (ctl, _commands) = crate::controller::test_controller();
        let mut app = App::new(Theme::dark(), cfg, "dsh-test".into());
        app.locale = crate::locale::Locale::En;
        (app, ctl, rx)
    }

    #[test]
    fn at_opens_the_browser_and_enter_inserts_the_mention() {
        let (mut app, ctl, _rx) = test_app();
        let before = app.input.buf().clone();
        app.handle_key(KeyEvent::new(KeyCode::Char('@'), KeyModifiers::NONE), &ctl);
        assert!(
            app.file_menu.is_some(),
            "the @file browser opens on a fresh token"
        );
        // Enter replaces the token with the workspace mention.
        app.file_menu_settle();
        assert!(app.file_menu.is_none());
        let after = app.input.buf();
        let mention = after.strip_prefix(&before).unwrap_or("");
        assert!(mention.starts_with('@'), "mention inserted: {mention:?}");
    }

    #[test]
    fn esc_dismiss_stays_closed_until_the_token_changes() {
        let (mut app, ctl, _rx) = test_app();
        app.handle_key(KeyEvent::new(KeyCode::Char('@'), KeyModifiers::NONE), &ctl);
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &ctl);
        assert!(app.file_menu.is_none(), "esc closes the browser");
        // The same token stays closed.
        app.refresh_file_menu();
        assert!(app.file_menu.is_none(), "dismissed token stays closed");
        // Typing more query text re-opens the browser.
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE), &ctl);
        assert!(
            app.file_menu.is_some(),
            "a changed token reopens the browser"
        );
        app.dismiss_file_menu();
        assert!(app.file_menu.is_none());
    }

    #[test]
    fn caret_leaving_the_token_closes_the_menu() {
        let (mut app, ctl, _rx) = test_app();
        app.handle_key(KeyEvent::new(KeyCode::Char('@'), KeyModifiers::NONE), &ctl);
        assert!(app.file_menu.is_some());
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE), &ctl);
        assert!(app.file_menu.is_none(), "whitespace ends the token");
        assert!(app.file_menu_dismissed.is_none());
    }

    /// A fixture workspace with a hidden `.env` the browser can reveal.
    struct Workspace {
        root: std::path::PathBuf,
    }

    impl Workspace {
        fn new() -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static N: AtomicU64 = AtomicU64::new(0);
            let root = std::env::temp_dir().join(format!(
                "abylab-at-menu-ws-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed),
            ));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("src/nested")).expect("create tree");
            std::fs::write(root.join("src/main.rs"), "").expect("write");
            std::fs::write(root.join("README.md"), "").expect("write");
            std::fs::write(root.join("notes.txt"), "").expect("write");
            Self { root }
        }
    }

    impl Drop for Workspace {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// ctrl+h is the explorer's own hidden-entries toggle, and it stays
    /// modal while the browser is open (the draft keeps its text).
    #[test]
    fn ctrl_h_toggles_hidden_files_in_the_browser() {
        let ws = Workspace::new();
        std::fs::write(ws.root.join(".env"), "").expect("write");
        let (mut app, ctl, _rx) = test_app_in(&ws.root.to_string_lossy());

        app.handle_key(KeyEvent::new(KeyCode::Char('@'), KeyModifiers::NONE), &ctl);
        fn hidden_state(app: &App) -> bool {
            app.file_menu
                .as_ref()
                .expect("menu open")
                .explorer()
                .show_hidden()
        }
        fn has_env(app: &App) -> bool {
            app.file_menu
                .as_ref()
                .expect("menu open")
                .explorer()
                .files()
                .iter()
                .any(|f| f.name == ".env")
        }
        assert!(!hidden_state(&app));
        assert!(!has_env(&app), ".env hidden by default");

        app.handle_key(
            KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL),
            &ctl,
        );
        assert!(hidden_state(&app), "ctrl+h reveals hidden entries");
        assert!(has_env(&app), ".env listed while hidden shown");
        assert_eq!(app.input.buf(), "@", "the toggle is modal, not typed");

        // Toggling back hides them again and the browser still navigates.
        app.handle_key(
            KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL),
            &ctl,
        );
        assert!(!hidden_state(&app));
        assert!(!has_env(&app), ".env hidden again");
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &ctl); // src/
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &ctl); // README.md
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);
        assert_eq!(app.input.buf(), "@README.md");
    }

    /// The `/` menu and the `@` browser are mutually exclusive: a banner
    /// command draft never opens the mention browser under it.
    #[test]
    fn slash_draft_does_not_open_the_browser() {
        let (mut app, ctl, _rx) = test_app();
        for ch in "/th".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &ctl);
        }
        assert!(app.slash_completion_open(), "the / menu owns the band");

        app.handle_key(KeyEvent::new(KeyCode::Char('@'), KeyModifiers::NONE), &ctl);
        assert!(
            app.file_menu.is_none(),
            "slash context never opens the @ menu"
        );

        // Drop the command prefix and the browser takes over.
        for _ in 0..4 {
            app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE), &ctl);
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('@'), KeyModifiers::NONE), &ctl);
        assert!(app.file_menu.is_some(), "a plain @ opens the browser");
    }

    /// Send-now (ctrl+enter) clears the draft — the browser must not
    /// survive the send and float over the busy transcript.
    #[test]
    fn send_now_closes_the_browser() {
        let ws = Workspace::new();
        let (mut app, ctl, _rx) = test_app_in(&ws.root.to_string_lossy());
        app.handle_key(KeyEvent::new(KeyCode::Char('@'), KeyModifiers::NONE), &ctl);
        assert!(app.file_menu.is_some());

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL), &ctl);
        assert!(app.file_menu.is_none(), "the send closes the browser");
    }

    /// Typing narrows the listing itself (Martty's live filter), not just
    /// the highlight: non-matching entries leave the popup.
    #[test]
    fn browser_filter_narrows_the_listing() {
        let ws = Workspace::new();
        let (mut app, ctl, _rx) = test_app_in(&ws.root.to_string_lossy());
        for ch in "@read".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &ctl);
        }

        let frame = crate::ui::dump_frame(&mut app, 100, 24);
        assert!(frame.contains("README.md"), "the match stays:\n{frame}");
        assert!(
            !frame.contains("notes.txt") && !frame.contains("src/"),
            "non-matching entries leave the listing:\n{frame}"
        );
    }

    /// The browser's hint row names the modal keys, ctrl+h included.
    #[test]
    fn browser_hint_names_the_hidden_toggle() {
        let ws = Workspace::new();
        let (mut app, ctl, _rx) = test_app_in(&ws.root.to_string_lossy());
        app.handle_key(KeyEvent::new(KeyCode::Char('@'), KeyModifiers::NONE), &ctl);

        let frame = crate::ui::dump_frame(&mut app, 100, 24);
        assert!(frame.contains("ctrl+h hidden"), "hint row:\n{frame}");
        assert!(frame.contains("enter pick"), "hint row:\n{frame}");
    }

    /// Tab / → on a directory rewrites the token to `@dir/` *and* takes the
    /// browser inside: the listing must be the child's. The drill used to
    /// hand the browser a query that still carried the `@` (`@src/`), so the
    /// filter matched nothing, the popup emptied down to `../` and the cwd
    /// never moved.
    #[test]
    fn tab_and_right_drill_into_the_selected_directory() {
        fn names(app: &App) -> Vec<String> {
            app.file_menu
                .as_ref()
                .expect("browser open")
                .explorer()
                .files()
                .iter()
                .map(|f| f.name.clone())
                .collect()
        }
        for key in [KeyCode::Tab, KeyCode::Right] {
            let ws = Workspace::new();
            let (mut app, ctl, _rx) = test_app_in(&ws.root.to_string_lossy());
            for ch in "@src".chars() {
                app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &ctl);
            }
            assert_eq!(
                app.file_menu
                    .as_ref()
                    .expect("browser open")
                    .explorer()
                    .current()
                    .name,
                "src/",
                "the query preselected the directory"
            );

            app.handle_key(KeyEvent::new(key, KeyModifiers::NONE), &ctl);

            assert_eq!(app.input.buf(), "@src/", "{key:?} keeps drilling open");
            let menu = app.file_menu.as_ref().expect("browser stays open");
            assert_eq!(
                menu.explorer().cwd(),
                &ws.root.join("src"),
                "{key:?} enters src/"
            );
            assert_eq!(names(&app), ["../", "nested/", "main.rs"], "{key:?}");
            let frame = crate::ui::dump_frame(&mut app, 100, 24);
            assert!(
                frame.contains("nested/") && !frame.contains("README.md"),
                "{key:?} paints the child listing:\n{frame}"
            );

            // Enter settles the drilled dir into a mention from the child.
            app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &ctl);
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);
            assert_eq!(app.input.buf(), "@src/nested/", "{key:?}");
        }
    }

    /// A quoted token keeps its quote open across the drill (`@"dir with
    /// space/`), and the browser lands inside it.
    #[test]
    fn tab_drills_into_a_quoted_directory() {
        let ws = Workspace::new();
        std::fs::create_dir_all(ws.root.join("with space")).expect("create dir");
        let (mut app, ctl, _rx) = test_app_in(&ws.root.to_string_lossy());
        for ch in "@with".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &ctl);
        }
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &ctl);

        assert_eq!(app.input.buf(), "@\"with space/");
        let menu = app.file_menu.as_ref().expect("browser stays open");
        assert_eq!(menu.explorer().cwd(), &ws.root.join("with space"));
        assert!(menu.quoted(), "the quoted form survives the drill");
    }

    /// The follow search (`@nested` with no `nested*` in the root hops the
    /// browser into `src/`) plus the drill: the token jumps to the full
    /// workspace-relative path and the listing is the nested directory's.
    #[test]
    fn tab_drills_after_the_follow_search() {
        let ws = Workspace::new();
        let (mut app, ctl, _rx) = test_app_in(&ws.root.to_string_lossy());
        for ch in "@nested".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), &ctl);
        }
        assert_eq!(
            app.file_menu
                .as_ref()
                .expect("browser open")
                .explorer()
                .cwd(),
            &ws.root.join("src"),
            "the follow search landed in src/"
        );

        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &ctl);
        assert_eq!(app.input.buf(), "@src/nested/");
        assert_eq!(
            app.file_menu
                .as_ref()
                .expect("browser stays open")
                .explorer()
                .cwd(),
            &ws.root.join("src/nested")
        );
    }
}

#[cfg(test)]
mod resume_replay_tests {
    use super::*;
    use std::sync::mpsc::Receiver;

    fn fresh_root() -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "abylab-resume-replay-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed),
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir.to_string_lossy().into_owned()
    }

    fn test_cfg() -> RuntimeConfig {
        RuntimeConfig {
            messages: Default::default(),
            web: Default::default(),
            workspace: "/tmp".into(),
            home: fresh_root(),
            sessions_root: fresh_root(),
            provider: "deepseek-official".into(),
            model: "deepseek-v4-flash".into(),
            max_tokens: None,
            base_url: None,
            api_key: None,
            key_origin: None,
        }
    }

    fn test_app() -> (App, Controller, Receiver<AppEvent>) {
        let cfg = test_cfg();
        let (_tx, rx) = std::sync::mpsc::channel::<AppEvent>();
        let (ctl, _commands) = crate::controller::test_controller();
        let mut app = App::new(Theme::dark(), cfg, "dsh-test".into());
        app.locale = crate::locale::Locale::En;
        (app, ctl, rx)
    }

    #[test]
    fn plan_snapshots_drive_the_composer_todo_line() {
        let (mut app, ctl, _rx) = test_app();
        let todos = vec![
            crate::events::PlanItem {
                content: "inspect".into(),
                status: crate::events::PlanStatus::Completed,
            },
            crate::events::PlanItem {
                content: "patch".into(),
                status: crate::events::PlanStatus::InProgress,
            },
            crate::events::PlanItem {
                content: "test".into(),
                status: crate::events::PlanStatus::Pending,
            },
        ];

        app.handle(
            AppEvent::Ui(crate::events::UiEvent::Plan {
                session: "dsh-test".into(),
                summary: "1 of 3 done · now: patch · 1 pending".into(),
                todos: todos.clone(),
                active: Some("patch".into()),
                active_extra: 1,
                completed: 1,
                total: 3,
            }),
            &ctl,
        );
        assert_eq!(
            app.plan,
            Some(crate::events::PlanProgress {
                todos: todos.clone(),
                active: Some("patch".into()),
                active_extra: 1,
                completed: 1,
                total: 3,
            }),
            "a committed todo_write reaches the cap row"
        );

        // The driver's blank plan event (no list, or an explicit clear) takes
        // the todo line away again.
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::Plan {
                session: "dsh-test".into(),
                summary: String::new(),
                todos: Vec::new(),
                active: None,
                active_extra: 0,
                completed: 0,
                total: 0,
            }),
            &ctl,
        );
        assert_eq!(app.plan, None);

        // A plan may never survive into the next session.
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::Plan {
                session: "dsh-test".into(),
                summary: "1 of 3 done · now: patch · 1 pending".into(),
                todos: todos.clone(),
                active: Some("patch".into()),
                active_extra: 0,
                completed: 1,
                total: 3,
            }),
            &ctl,
        );
        app.reset_session_ui();
        assert_eq!(app.plan, None);
    }

    /// The driver's live catalog fills an open `/model` picker (a query it now
    /// answers mid-turn), keeps the configured model selected when the
    /// provider lists it, and is remembered for the next picker opening.
    #[test]
    fn the_catalog_fills_the_open_model_picker_and_is_remembered() {
        let (mut app, ctl, _rx) = test_app();
        app.cfg.model = "deepseek-v4-flash".into();
        app.cfg.provider = "deepseek-official".into();
        app.open_model_picker(&ctl);
        assert!(matches!(
            app.picker.as_ref().expect("picker opens").kind,
            PickerKind::Model
        ));
        let stock = app.picker.as_ref().expect("picker").items.len();
        assert!(stock > 1, "the picker opens on its stock rows");

        app.handle(
            AppEvent::Ctl(CtlEvent::Catalog {
                models: vec![
                    crate::bus::CatalogModel {
                        provider: "coding-plan-b".into(),
                        id: "deepseek-v4-pro".into(),
                        name: "DeepSeek V4 Pro".into(),
                        vision: false,
                    },
                    crate::bus::CatalogModel {
                        provider: "deepseek-official".into(),
                        id: "deepseek-v4-flash".into(),
                        name: "DeepSeek V4 Flash".into(),
                        vision: true,
                    },
                ],
            }),
            &ctl,
        );
        let picker = app.picker.as_ref().expect("picker stays open");
        let ids: Vec<&str> = picker.items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["deepseek-v4-pro", "deepseek-v4-flash"]);
        assert_eq!(
            picker.sel, 1,
            "the configured model keeps the selection (provider included)"
        );
        assert_eq!(
            picker.items[1].meta, "deepseek-official · DeepSeek V4 Flash · vision",
            "the meta row names the provider, the label and vision"
        );

        // A reopened popup seeds the stock rows again (the driver re-fetches),
        // while the cached listing is what the `/model ` candidates offer.
        app.picker = None;
        app.open_model_picker(&ctl);
        assert_eq!(
            app.picker.as_ref().expect("picker reopens").items.len(),
            3,
            "stock presets + the configured model"
        );
        app.input.set("/model ".into());
        let candidates = app.slash_matches();
        assert_eq!(
            candidates
                .iter()
                .map(|e| e.desc.as_str())
                .collect::<Vec<_>>(),
            ["coding-plan-b", "deepseek-official"],
            "the provider rides the meta"
        );
        assert_eq!(
            candidates
                .iter()
                .filter_map(|e| e.completion.as_deref())
                .collect::<Vec<_>>(),
            ["/model deepseek-v4-pro", "/model deepseek-v4-flash"],
            "the completion inserts the id"
        );
    }

    /// The meta row's `↓ N` chip is the way back down: clicking it drops the
    /// scroll and follows the newest line again. The frame that draws the chip
    /// records the cell, hover brightens it, and an open modal swallows the
    /// click like it does for the other glyph buttons.
    #[test]
    fn clicking_the_scroll_chip_follows_the_tail_again() {
        let (mut app, ctl, _rx) = test_app();
        for i in 0..40 {
            app.transcript
                .push_user(format!("line {i}"), crate::transcript::Delivery::Delivered);
        }
        app.scroll_by(20);
        let _ = crate::ui::dump_frame(&mut app, 100, 14);
        let chip = app.scroll_btn.expect("the scrolled frame records the chip");
        assert!(app.scroll_up > 0);

        // Hover: the chip brightens (the pointer rests on it).
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: chip.x + 1,
            row: chip.y,
            modifiers: KeyModifiers::NONE,
        });
        assert!(app.hover_scroll_btn, "hover lands on the chip");

        // A modal owns the screen: the click is not the chip's while one is up.
        app.view_overlay = Some(crate::app::ViewOverlay {
            title: "status".into(),
            nodes: Vec::new(),
            scroll: 0,
        });
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: chip.x,
            row: chip.y,
            modifiers: KeyModifiers::NONE,
        });
        assert!(app.scroll_up > 0, "a modal swallows the click");
        app.view_overlay = None;

        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: chip.x,
            row: chip.y,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.scroll_up, 0, "the click follows the tail");
        assert!(app.needs_redraw);

        // A click that misses the chip leaves the scroll where it was.
        app.scroll_by(20);
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: chip.x.saturating_sub(6),
            row: chip.y,
            modifiers: KeyModifiers::NONE,
        });
        assert!(app.scroll_up > 0, "a miss keeps the scroll");

        // With the tail on screen the chip is gone, so nothing is clickable.
        app.scroll_up = 0;
        let _ = crate::ui::dump_frame(&mut app, 100, 14);
        assert!(app.scroll_btn.is_none());
        let _ = ctl;
    }

    /// The cap row's progress chip opens the checklist dialog; esc closes it,
    /// and a cleared checklist takes an open dialog down with it.
    #[test]
    fn todo_progress_chip_opens_and_closes_the_dialog() {
        let (mut app, ctl, _rx) = test_app();
        app.plan = Some(crate::events::PlanProgress {
            todos: vec![crate::events::PlanItem {
                content: "patch".into(),
                status: crate::events::PlanStatus::InProgress,
            }],
            active: Some("patch".into()),
            active_extra: 0,
            completed: 0,
            total: 1,
        });
        // The frame that draws the chip records its hit target.
        app.plan_chip = Some(ratatui::layout::Rect::new(20, 14, 8, 1));

        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 24,
            row: 14,
            modifiers: KeyModifiers::NONE,
        });
        assert!(app.todo_dialog.is_some(), "the progress chip is a button");

        app.handle(
            AppEvent::Term(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))),
            &ctl,
        );
        assert!(app.todo_dialog.is_none(), "esc closes the dialog");

        app.open_todo_dialog();
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::Plan {
                session: "dsh-test".into(),
                summary: String::new(),
                todos: Vec::new(),
                active: None,
                active_extra: 0,
                completed: 0,
                total: 0,
            }),
            &ctl,
        );
        assert!(
            app.todo_dialog.is_none(),
            "a cleared checklist closes the dialog"
        );
    }

    /// The `↥` button walks the session's user prompts: newest first, then one
    /// prompt back per click, and the oldest wraps to the newest. Each jump
    /// anchors the prompt at the top of the pane and flashes its rows.
    #[test]
    fn prompt_jump_walks_user_prompts_newest_first() {
        let (mut app, _ctl, _rx) = test_app();
        for text in ["first prompt", "second prompt", "third prompt"] {
            app.transcript
                .push_user(text.into(), crate::transcript::Delivery::Delivered);
            // Long bodies make each bubble several rows, so the anchor math
            // has room to move the viewport.
            app.transcript.apply(crate::events::UiEvent::TextDelta {
                session: "dsh-test".into(),
                text: "answer\n".repeat(6),
            });
        }
        app.chat_view.area = ratatui::layout::Rect::new(1, 0, 60, 4);
        let layout = app.transcript.layout(&app.theme, 60, app.spinner(), false);
        assert_eq!(layout.users.len(), 3);
        let newest = layout.users[2].cell;
        let middle = layout.users[1].cell;
        let oldest = layout.users[0].cell;

        app.jump_to_user_prompt();
        assert_eq!(
            app.prompt_jump_cell,
            Some(newest),
            "the newest prompt first"
        );
        let h = 4usize;
        let total = layout.lines.len();
        let anchor = |app: &App| total - app.scroll_up - h;
        assert_eq!(
            anchor(&app),
            layout.users[2].line.min(total - h),
            "the jumped prompt is anchored at the top"
        );
        assert_eq!(app.prompt_flash.map(|(cell, _)| cell), Some(newest));

        app.jump_to_user_prompt();
        assert_eq!(app.prompt_jump_cell, Some(middle), "then one prompt back");
        app.jump_to_user_prompt();
        assert_eq!(app.prompt_jump_cell, Some(oldest), "down to the oldest");
        app.jump_to_user_prompt();
        assert_eq!(
            app.prompt_jump_cell,
            Some(newest),
            "the oldest wraps around"
        );

        // The flash expires on the next tick after its window.
        app.prompt_flash = Some((newest, Instant::now() - Duration::from_millis(1)));
        app.tick();
        assert!(app.prompt_flash.is_none());
        assert!(app.prompt_flash_lines.is_none());
    }

    /// A session with no prompts says so instead of moving the viewport.
    #[test]
    fn prompt_jump_without_prompts_tips_instead_of_scrolling() {
        let (mut app, _ctl, _rx) = test_app();
        app.transcript.push_notice(
            crate::transcript::NoticeLevel::Info,
            "a notice, not a prompt".into(),
        );
        app.chat_view.area = ratatui::layout::Rect::new(1, 0, 60, 10);
        app.scroll_up = 3;

        app.jump_to_user_prompt();

        assert_eq!(app.scroll_up, 3, "the viewport stays put");
        assert!(app.prompt_jump_cell.is_none());
        assert!(
            app.tip
                .as_ref()
                .is_some_and(|(text, _)| text.contains("no user prompts")),
            "{:?}",
            app.tip
        );
    }

    #[test]
    fn session_bound_then_user_message_renders_replay() {
        let (mut app, ctl, _rx) = test_app();
        app.input.history.push("old session prompt".into());
        app.input.set("unsent draft".into());
        app.session_switch = Some(SessionSwitch::Resume("persist-demo".into()));
        app.handle(
            AppEvent::Ctl(CtlEvent::SessionBound {
                session_id: "persist-demo".into(),
                notice: Some("resumed · 1 turns".into()),
                model: None,
                effort: None,
            }),
            &ctl,
        );
        assert!(
            app.input.history.is_empty(),
            "binding the resumed session drops the previous session's recall ring"
        );
        assert_eq!(
            app.input.buf(),
            "unsent draft",
            "switching sessions still preserves an unsent draft"
        );
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::UserMessage {
                session: "persist-demo".into(),
                text: "first persisted prompt".into(),
            }),
            &ctl,
        );
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::UserMessage {
                session: "persist-demo".into(),
                text: "hello persistence".into(),
            }),
            &ctl,
        );
        let users: Vec<&str> = app
            .transcript
            .cells
            .iter()
            .filter_map(|cell| match &cell.kind {
                crate::transcript::CellKind::User { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            users.iter().any(|t| t.contains("hello persistence")),
            "replayed user line lands in the transcript: {users:?}"
        );
        assert_eq!(
            app.input.history,
            ["first persisted prompt", "hello persistence"],
            "replayed prompts rebuild the composer's recall ring in order"
        );

        app.history_prev_from_draft();
        assert_eq!(app.input.buf(), "hello persistence");
        app.history_prev();
        assert_eq!(app.input.buf(), "first persisted prompt");
        app.history_next();
        assert_eq!(app.input.buf(), "hello persistence");
        app.history_next();
        assert_eq!(app.input.buf(), "unsent draft");
    }
}

/// The composer cap's `:branch` suffix: seeded from the workspace once at
/// startup, then re-checked on the tick throttle so a checkout made
/// mid-session (the agent's shell tool, another terminal) reaches the label.
#[cfg(test)]
mod git_branch_tests {
    use super::*;

    fn fresh_root() -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "dsh-tui-git-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed),
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir.to_string_lossy().into_owned()
    }

    /// A workspace directory whose `.git/HEAD` points at `branch`.
    fn repo(branch: &str) -> String {
        let workspace = fresh_root();
        std::fs::create_dir_all(std::path::Path::new(&workspace).join(".git")).unwrap();
        std::fs::write(
            std::path::Path::new(&workspace).join(".git/HEAD"),
            format!("ref: refs/heads/{branch}\n"),
        )
        .unwrap();
        workspace
    }

    fn test_app(workspace: &str) -> App {
        let cfg = RuntimeConfig {
            messages: Default::default(),
            web: Default::default(),
            workspace: workspace.into(),
            home: fresh_root(),
            sessions_root: fresh_root(),
            provider: "deepseek".into(),
            model: "deepseek-chat".into(),
            max_tokens: None,
            base_url: None,
            api_key: None,
            key_origin: None,
        };
        let (_tx, _rx) = std::sync::mpsc::channel::<AppEvent>();
        App::new(crate::theme::Theme::dark(), cfg, "dsh-test".into())
    }

    #[test]
    fn startup_seeds_the_branch_from_the_workspace_head() {
        assert_eq!(test_app(&repo("main")).git_branch.as_deref(), Some("main"));
        // A workspace that is not a checkout keeps the cap path-only.
        assert_eq!(test_app("/work/acme/not-a-repo").git_branch, None);
    }

    #[test]
    fn tick_picks_up_a_checkout_on_the_throttled_cadence() {
        let workspace = repo("main");
        let mut app = test_app(&workspace);
        std::fs::write(
            std::path::Path::new(&workspace).join(".git/HEAD"),
            "ref: refs/heads/feature/next\n",
        )
        .unwrap();

        // Inside the window: no re-read, and no repaint either.
        app.git_check_at = Instant::now();
        app.needs_redraw = false;
        app.tick();
        assert_eq!(
            app.git_branch.as_deref(),
            Some("main"),
            "the throttled tick must not re-read HEAD"
        );
        assert!(!app.needs_redraw);

        // Past it, the cap label follows the checkout.
        app.git_check_at = Instant::now() - GIT_CHECK_INTERVAL;
        app.needs_redraw = false;
        app.tick();
        assert_eq!(app.git_branch.as_deref(), Some("feature/next"));
        assert!(app.needs_redraw, "a branch change repaints the cap");
    }
}

#[cfg(test)]
mod program_status_tests {
    use super::*;
    use crate::program_status::{BlockedKind, ProgramState};
    use abylab_backend::{PlanItem, PlanStatus, TurnStatus, UserQuestion, UserQuestionOption};

    fn make_app(api_key: Option<&str>, locale: Locale) -> (App, Controller) {
        let dir = std::env::temp_dir().join(format!(
            "aby-progstatus-{}-{}",
            std::process::id(),
            timestamp()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let cfg = RuntimeConfig {
            messages: Default::default(),
            web: Default::default(),
            workspace: dir.to_string_lossy().into_owned(),
            home: dir.to_string_lossy().into_owned(),
            sessions_root: dir.join("sessions").to_string_lossy().into_owned(),
            provider: "deepseek".into(),
            model: "deepseek-flash".into(),
            max_tokens: None,
            base_url: None,
            api_key: api_key.map(str::to_string),
            key_origin: api_key.map(|_| crate::runtime::KeyOrigin::Stored),
        };
        let mut app = App::new(crate::theme::Theme::dark(), cfg, "aby-root".into());
        app.locale = locale;
        app.transcript.set_locale(locale);
        let (ctl, _rx) = crate::controller::test_controller();
        (app, ctl)
    }

    fn ask_options() -> Vec<PermissionAskOption> {
        vec![
            PermissionAskOption {
                option_id: "reject".into(),
                kind: "reject_once".into(),
                name: "Reject".into(),
            },
            PermissionAskOption {
                option_id: "allow".into(),
                kind: "allow_once".into(),
                name: "Allow once".into(),
            },
        ]
    }

    fn simple_question(header: Option<&str>, question: &str) -> UserQuestion {
        UserQuestion {
            id: "q1".into(),
            question: question.into(),
            header: header.map(str::to_string),
            options: vec![UserQuestionOption {
                label: "Yes".into(),
                description: None,
            }],
            multi_select: false,
        }
    }

    #[test]
    fn unauthenticated_app_reports_blocked_auth_in_active_locale() {
        let (mut app, _ctl) = make_app(None, Locale::Zh);
        let snap = app.program_status_snapshot();
        assert_eq!(snap.root.state, ProgramState::Blocked);
        assert_eq!(snap.root.kind, Some(BlockedKind::Auth));
        assert_eq!(snap.root.msg.as_deref(), Some("需要配置 API Key (/login)"));

        app.locale = Locale::En;
        let snap_en = app.program_status_snapshot();
        assert_eq!(snap_en.root.state, ProgramState::Blocked);
        assert_eq!(snap_en.root.kind, Some(BlockedKind::Auth));
        assert_eq!(
            snap_en.root.msg.as_deref(),
            Some("API key required (/login)")
        );

        app.cfg.api_key = Some("sk-test".into());
        assert_eq!(app.program_status_snapshot().root.state, ProgramState::Idle);
    }

    #[test]
    fn root_turn_lifecycle_covers_working_plan_blocked_done_and_ack() {
        let (mut app, ctl) = make_app(Some("sk-test"), Locale::En);
        assert_eq!(app.program_status_snapshot().root.state, ProgramState::Idle);

        // Turn starts + plan progress + tool call
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::TurnStart {
                session: "aby-root".into(),
                turn: 1,
            }),
            &ctl,
        );
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::SessionStatus {
                session: "aby-root".into(),
                running: true,
            }),
            &ctl,
        );
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::Plan {
                session: "aby-root".into(),
                summary: "1/4".into(),
                todos: vec![
                    PlanItem {
                        content: "Read".into(),
                        status: PlanStatus::Completed,
                    },
                    PlanItem {
                        content: "Patch".into(),
                        status: PlanStatus::InProgress,
                    },
                    PlanItem {
                        content: "Test".into(),
                        status: PlanStatus::Pending,
                    },
                    PlanItem {
                        content: "Ship".into(),
                        status: PlanStatus::Pending,
                    },
                ],
                active: Some("Patch".into()),
                active_extra: 0,
                completed: 1,
                total: 4,
            }),
            &ctl,
        );
        let snap = app.program_status_snapshot();
        assert_eq!(snap.root.state, ProgramState::Working);
        assert_eq!(snap.root.progress, Some(25));
        assert_eq!(snap.root.msg.as_deref(), Some("1/4 · Patch"));

        // Running tool overrides plan label in msg
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::ToolCall {
                session: "aby-root".into(),
                call_id: "c1".into(),
                name: "bash".into(),
                arguments: r#"{"command":"cargo test"}"#.into(),
            }),
            &ctl,
        );
        let snap = app.program_status_snapshot();
        assert_eq!(snap.root.state, ProgramState::Working);
        assert_eq!(snap.root.msg.as_deref(), Some("bash · cargo test"));

        // Root permission ask blocks root
        let (ptx, _prx) = tokio::sync::oneshot::channel();
        app.handle(
            AppEvent::PermissionAsk {
                session: "aby-root".into(),
                title: "allow bash?".into(),
                options: ask_options(),
                reply: ptx,
            },
            &ctl,
        );
        let snap = app.program_status_snapshot();
        assert_eq!(snap.root.state, ProgramState::Blocked);
        assert_eq!(snap.root.kind, Some(BlockedKind::Permission));
        assert_eq!(snap.root.progress, Some(25));
        assert_eq!(snap.root.msg.as_deref(), Some("allow bash?"));

        // Answer permission ask -> resumes working
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);
        assert_eq!(
            app.program_status_snapshot().root.state,
            ProgramState::Working
        );

        // Root user question blocks root
        let (qtx, _qrx) = tokio::sync::oneshot::channel();
        app.handle(
            AppEvent::UserQuestion {
                session: "aby-root".into(),
                question: simple_question(Some("Deploy target"), "Which region?"),
                reply: qtx,
            },
            &ctl,
        );
        let snap = app.program_status_snapshot();
        assert_eq!(snap.root.state, ProgramState::Blocked);
        assert_eq!(snap.root.kind, Some(BlockedKind::Question));
        assert_eq!(snap.root.msg.as_deref(), Some("Deploy target"));

        // Answer question -> resumes working
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);
        assert_eq!(
            app.program_status_snapshot().root.state,
            ProgramState::Working
        );

        // Turn completes and settles -> done
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::TurnEnd {
                session: "aby-root".into(),
                turn: 1,
                kind: TurnStatus::Completed,
                error: None,
                usage: Default::default(),
            }),
            &ctl,
        );
        // Intermediate TurnEnd before SessionStatus(false) (e.g. /goal round) stays working
        assert_eq!(
            app.program_status_snapshot().root.state,
            ProgramState::Working
        );

        app.handle(
            AppEvent::Ui(crate::events::UiEvent::SessionStatus {
                session: "aby-root".into(),
                running: false,
            }),
            &ctl,
        );
        let snap = app.program_status_snapshot();
        assert_eq!(snap.root.state, ProgramState::Done);
        assert_eq!(snap.root.msg.as_deref(), Some("Completed"));

        // FocusGained acknowledges done -> idle
        app.handle(AppEvent::Term(Event::FocusGained), &ctl);
        assert_eq!(app.program_status_snapshot().root.state, ProgramState::Idle);
    }

    #[test]
    fn interrupt_reports_idle_and_failures_report_error() {
        let (mut app, ctl) = make_app(Some("sk-test"), Locale::En);

        app.handle(
            AppEvent::Ui(crate::events::UiEvent::SessionStatus {
                session: "aby-root".into(),
                running: true,
            }),
            &ctl,
        );
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::TurnEnd {
                session: "aby-root".into(),
                turn: 1,
                kind: TurnStatus::Interrupted,
                error: None,
                usage: Default::default(),
            }),
            &ctl,
        );
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::SessionStatus {
                session: "aby-root".into(),
                running: false,
            }),
            &ctl,
        );
        assert_eq!(app.program_status_snapshot().root.state, ProgramState::Idle);

        // Turn error -> error state until acknowledged
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::SessionStatus {
                session: "aby-root".into(),
                running: true,
            }),
            &ctl,
        );
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::TurnEnd {
                session: "aby-root".into(),
                turn: 2,
                kind: TurnStatus::Error,
                error: Some("rate limited".into()),
                usage: Default::default(),
            }),
            &ctl,
        );
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::SessionStatus {
                session: "aby-root".into(),
                running: false,
            }),
            &ctl,
        );
        let snap = app.program_status_snapshot();
        assert_eq!(snap.root.state, ProgramState::Error);
        assert_eq!(snap.root.msg.as_deref(), Some("rate limited"));

        // Key press clears error back to idle
        app.handle(
            AppEvent::Term(Event::Key(KeyEvent::new(
                KeyCode::Char('a'),
                KeyModifiers::NONE,
            ))),
            &ctl,
        );
        assert_eq!(app.program_status_snapshot().root.state, ProgramState::Idle);
    }

    #[test]
    fn subagent_asks_attribute_to_child_records_without_blocking_root() {
        let (mut app, ctl) = make_app(Some("sk-test"), Locale::En);
        let child_id = "agent-0123456789abcdef0123456789abcdef";
        let grandchild_id = "agent-fedcba9876543210fedcba9876543210";

        app.handle(
            AppEvent::Ui(crate::events::UiEvent::SessionStatus {
                session: "aby-root".into(),
                running: true,
            }),
            &ctl,
        );
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::SubagentStarted {
                parent: "aby-root".into(),
                child: child_id.into(),
                label: Some("Research".into()),
            }),
            &ctl,
        );
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::SubagentStarted {
                parent: child_id.into(),
                child: grandchild_id.into(),
                label: Some("Verify".into()),
            }),
            &ctl,
        );

        // Child asks permission, grandchild asks a question
        let (ptx, _prx) = tokio::sync::oneshot::channel();
        app.handle(
            AppEvent::PermissionAsk {
                session: child_id.into(),
                title: "allow bash?".into(),
                options: ask_options(),
                reply: ptx,
            },
            &ctl,
        );
        let (qtx, _qrx) = tokio::sync::oneshot::channel();
        app.handle(
            AppEvent::UserQuestion {
                session: grandchild_id.into(),
                question: simple_question(None, "Ship now?"),
                reply: qtx,
            },
            &ctl,
        );

        let snap = app.program_status_snapshot();
        // Root stays working; each subagent carries its own blocked state
        assert_eq!(snap.root.state, ProgramState::Working);
        assert_eq!(snap.children.len(), 2);

        let child_rec = &snap.children[0];
        assert_eq!(child_rec.id.as_deref(), Some("agent-0123456789abcdef"));
        assert_eq!(child_rec.state, ProgramState::Blocked);
        assert_eq!(child_rec.kind, Some(BlockedKind::Permission));
        assert_eq!(child_rec.title.as_deref(), Some("Research"));
        assert_eq!(child_rec.msg.as_deref(), Some("allow bash?"));

        let grand_rec = &snap.children[1];
        assert_eq!(
            grand_rec.id.as_deref(),
            Some("agent-0123456789abcdef/agent-fedcba9876543210")
        );
        assert_eq!(grand_rec.state, ProgramState::Blocked);
        assert_eq!(grand_rec.kind, Some(BlockedKind::Question));
        assert_eq!(grand_rec.title.as_deref(), Some("Verify"));
        assert_eq!(grand_rec.msg.as_deref(), Some("Ship now?"));

        // Answer both asks, finish child while grandchild keeps running in background
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &ctl);
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::SubagentFinished {
                child: child_id.into(),
            }),
            &ctl,
        );
        let snap = app.program_status_snapshot();
        let child_after = snap
            .children
            .iter()
            .find(|c| c.id.as_deref() == Some("agent-0123456789abcdef"))
            .expect("finished child record");
        let grand_after = snap
            .children
            .iter()
            .find(|c| c.id.as_deref() == Some("agent-0123456789abcdef/agent-fedcba9876543210"))
            .expect("running grandchild record");
        assert_eq!(child_after.state, ProgramState::Done);
        assert_eq!(grand_after.state, ProgramState::Working);

        // Parent turn settles: finished child is cleared, still-running grandchild survives
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::TurnEnd {
                session: "aby-root".into(),
                turn: 1,
                kind: TurnStatus::Completed,
                error: None,
                usage: Default::default(),
            }),
            &ctl,
        );
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::SessionStatus {
                session: "aby-root".into(),
                running: false,
            }),
            &ctl,
        );
        let snap = app.program_status_snapshot();
        assert_eq!(snap.root.state, ProgramState::Done);
        assert_eq!(snap.children.len(), 1);
        assert_eq!(
            snap.children[0].id.as_deref(),
            Some("agent-0123456789abcdef/agent-fedcba9876543210")
        );
        assert_eq!(snap.children[0].state, ProgramState::Working);

        // Background grandchild finishes with error while root is idle, then ack clears it
        app.handle(AppEvent::Term(Event::FocusGained), &ctl);
        assert_eq!(app.program_status_snapshot().root.state, ProgramState::Idle);
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::TurnEnd {
                session: grandchild_id.into(),
                turn: 1,
                kind: TurnStatus::Error,
                error: Some("build failed".into()),
                usage: Default::default(),
            }),
            &ctl,
        );
        app.handle(
            AppEvent::Ui(crate::events::UiEvent::SubagentFinished {
                child: grandchild_id.into(),
            }),
            &ctl,
        );
        let snap = app.program_status_snapshot();
        assert_eq!(snap.children.len(), 1);
        assert_eq!(snap.children[0].state, ProgramState::Error);
        assert_eq!(snap.children[0].msg.as_deref(), Some("build failed"));

        app.handle(AppEvent::Term(Event::FocusGained), &ctl);
        assert!(app.program_status_snapshot().children.is_empty());
    }
}
