//! iced chrome around [`crate::palette::Palette`].

use std::path::PathBuf;
use std::time::Duration;

use iced::event::{self, Event};
use iced::keyboard::{self, Key, key::Named};
use iced::window;
use iced::{Element, Font, Pixels, Subscription, Task, time};

use vissue_core::config::Layout;
use vissue_core::process_env;

use crate::attach;
use crate::keys::ActionId;
use crate::palette::{BoardFilter, DetailTab, Palette, PaletteKey};
use crate::summon;
use crate::theme;

const HUD_W: f32 = 960.0;
const HUD_H: f32 = 760.0;
/// Guest-activate attempts after a show. Attempt 0 often runs before
/// iced has Wayland handles.
const ACTIVATE_TRIES: u8 = 6;

/// First-paint inputs for the board.
#[derive(Clone, Debug)]
pub struct BootOpts {
    /// Vault root and project prefix.
    pub layout: Layout,
    /// Control socket to attach after first paint.
    pub socket: PathBuf,
    /// Skip the socket and stay on [`vissue_tui::CoreBackend`].
    pub offline: bool,
    /// Identity stamped on claims and updates.
    pub agent: String,
    /// Whether the window starts mapped.
    pub visible: bool,
}

/// iced messages. Mapping from native keys lives here so view stays dumb.
#[derive(Debug, Clone)]
pub enum Message {
    /// Board key after native mapping.
    Key(PaletteKey),
    /// 50 ms poll: serve wait plus summon socket.
    Tick,
    /// Latest iced window id, once the shell reports one.
    WindowId(Option<window::Id>),
    /// Window close request: leave the process while mapped.
    Close(window::Id),
    /// Compositor deleted the surface: exit if mapped, clear if hidden.
    Closed(window::Id),
    /// Switch the list filter chip.
    Filter(BoardFilter),
    /// Select the row with this issue id.
    SelectId(String),
    /// Toggle DONE on this issue id.
    ToggleDone(String),
    /// Replace the search query with what was typed.
    QueryChanged(String),
    /// Empty the search and leave it.
    QueryCleared,
    /// Replace the add-task draft.
    AddChanged(String),
    /// Replace the logbook note draft.
    NoteChanged(String),
    /// The deed accession field changed.
    DeedChanged(String),
    /// Focus the add-task field.
    FocusAdd,
    /// Open this detail tab.
    DetailTab(DetailTab),
    /// Collapse or expand this project group.
    ToggleProject(String),
    /// Enter this project from the home list.
    SelectProject(String),
    /// Enter the home-list card at this index.
    PickProject(usize),
    /// Home project list scroll window.
    ProjectScroll(icedtea::collection::VisibleWindow),
    /// Task board scroll window.
    TaskScroll(icedtea::collection::VisibleWindow),
    /// Return to the home project list.
    LeaveProject,
    /// Copy a markdown link target.
    MdLink(String),
    /// Expand or collapse a Tree-tab node.
    TreeToggle(u64),
    /// Expand every Tree-tab node that has children.
    TreeExpandAll,
    /// Collapse every Tree-tab node that has children.
    TreeCollapseAll,
    /// Highlight the issue under a Tree-tab node.
    TreePick(u64),
    /// Open this issue as the selected board row.
    OpenIssue(String),
    /// Drag-select inside a read-only detail field.
    SelectField(String, iced::widget::text_editor::Action),
    /// Drag the list/detail sash.
    Sash(icedtea::layout::SashEvent),
    /// Window height changed.
    WindowResized(f32),
    /// Discarded click (tab-bar close, unused).
    Noop,
    /// Run this catalog action from the command palette.
    CommandRun(ActionId),
    /// Pixel offset of the issue-body preview scroller.
    PreviewScrolled(f32),
    /// Guest xdg-activation finished. `true` consumed the token.
    ActivationApplied(bool),
}

/// iced application state.
#[derive(Debug)]
pub struct HudApp {
    /// Overlay state the view reads.
    pub palette: Palette,
    window_id: Option<window::Id>,
    /// Reserved id for an in-flight `window::open`. Late completions
    /// after hide must not restore a closed surface.
    opening: Option<window::Id>,
    /// The decorated pop-out window, while one is open. The overlay stays
    /// down until it closes.
    popout_id: Option<window::Id>,
    /// Reserved id for an in-flight pop-out open.
    opening_popout: Option<window::Id>,
    /// Set by the tray's Quit; read on the tick.
    tray_quit: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Remaining Sway IPC attempts after a show. Zero when placed or
    /// Sway is absent.
    place_tries: u8,
    /// Remaining guest-activate attempts while a token is pending.
    activate_tries: u8,
    /// True while `window::run` for activation is in flight.
    activating: bool,
}

impl HudApp {
    fn from_palette(palette: Palette) -> Self {
        let activate_tries = if palette.pending_token().is_some() {
            ACTIVATE_TRIES
        } else {
            0
        };
        Self {
            palette,
            window_id: None,
            opening: None,
            popout_id: None,
            opening_popout: None,
            tray_quit: None,
            place_tries: 0,
            activate_tries,
            activating: false,
        }
    }

    /// Compositor close leaves the process only while the overlay is mapped.
    fn close_exits(&self) -> bool {
        self.palette.visible()
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::WindowId(id) => {
                if id.is_some() && id == self.opening_popout {
                    self.opening_popout = None;
                    return Task::none();
                }
                if id != self.opening {
                    return Task::none();
                }
                self.opening = None;
                self.window_id = id;
                if self.palette.visible() {
                    self.place_tries = 20;
                    self.try_place();
                    return self.activate_if_ready();
                }
                Task::none()
            }
            Message::Tick => {
                if self
                    .tray_quit
                    .as_ref()
                    .is_some_and(|q| q.load(std::sync::atomic::Ordering::Relaxed))
                {
                    return iced::exit();
                }
                self.palette.poll_updates();
                self.try_place();
                if let Some(req) = summon::try_recv() {
                    let was = self.palette.visible();
                    self.palette.apply_summon(&req);
                    if self.palette.pending_token().is_some() {
                        self.activate_tries = ACTIVATE_TRIES;
                    } else {
                        self.activate_tries = 0;
                    }
                    if was != self.palette.visible() {
                        let place = self.sync_window();
                        return Task::batch([place, self.activate_if_ready()]);
                    }
                    return self.activate_if_ready();
                }
                self.activate_if_ready()
            }
            Message::ActivationApplied(ok) => {
                self.activating = false;
                if ok {
                    self.palette.take_pending_token();
                    self.activate_tries = 0;
                    return Task::none();
                }
                Task::none()
            }
            Message::Close(id) => {
                if Some(id) == self.popout_id {
                    // The pop-out closes; the HUD stays, hidden, for the next
                    // summon.
                    self.popout_id = None;
                    self.opening_popout = None;
                    self.palette.hide();
                    return window::close(id);
                }
                if self.close_exits() {
                    iced::exit()
                } else {
                    Task::none()
                }
            }
            Message::Closed(id) => {
                if Some(id) == self.popout_id {
                    self.popout_id = None;
                    return Task::none();
                }
                self.opening = None;
                if self.close_exits() {
                    iced::exit()
                } else {
                    self.window_id = None;
                    Task::none()
                }
            }
            Message::Filter(filter) => {
                self.palette.set_filter(filter);
                Task::none()
            }
            Message::SelectId(id) => {
                let before = self.palette.preview_offset();
                self.palette.select_id(&id);
                self.sync_preview_scroll(before)
            }
            Message::ToggleDone(id) => {
                self.palette.toggle_done(&id);
                Task::none()
            }
            Message::QueryChanged(q) => {
                // Emptied by hand, the field keeps typing: the next letter is
                // the start of another search and not a key of the board.
                if q.is_empty() {
                    self.palette.set_query(q);
                } else {
                    self.palette.type_query(q);
                }
                Task::none()
            }
            Message::QueryCleared => {
                self.palette.type_query("");
                Task::none()
            }
            Message::AddChanged(text) => {
                self.palette.set_add_draft(text);
                Task::none()
            }
            Message::NoteChanged(text) => {
                self.palette.set_note_draft(text);
                Task::none()
            }
            Message::DeedChanged(text) => {
                self.palette.set_deed_draft(text);
                Task::none()
            }
            Message::FocusAdd => {
                self.palette.focus_add();
                Task::none()
            }
            Message::DetailTab(tab) => {
                self.palette.set_detail_tab(tab);
                Task::none()
            }
            Message::ToggleProject(project) => {
                self.palette.toggle_project(&project);
                Task::none()
            }
            Message::SelectProject(project) => {
                self.palette.enter_project(&project);
                Task::none()
            }
            Message::PickProject(index) => {
                if let Some(name) = self
                    .palette
                    .project_cards()
                    .get(index)
                    .map(|card| card.name.clone())
                {
                    self.palette.enter_project(&name);
                }
                Task::none()
            }
            Message::ProjectScroll(window) => {
                self.palette.set_project_window(window);
                Task::none()
            }
            Message::TaskScroll(window) => {
                self.palette.set_task_window(window);
                Task::none()
            }
            Message::LeaveProject => {
                self.palette.leave_project();
                Task::none()
            }
            Message::MdLink(url) => {
                self.palette.set_clipboard(url);
                Task::none()
            }
            Message::TreeToggle(id) => {
                self.palette.toggle_tree_node(id);
                Task::none()
            }
            Message::TreeExpandAll => {
                self.palette.set_tree_expanded(true);
                Task::none()
            }
            Message::TreeCollapseAll => {
                self.palette.set_tree_expanded(false);
                Task::none()
            }
            Message::TreePick(id) => {
                self.palette.select_tree_node(id);
                Task::none()
            }
            Message::OpenIssue(id) => {
                self.palette.open_issue(&id);
                Task::none()
            }
            Message::SelectField(id, action) => {
                self.palette.perform_select(&id, action);
                Task::none()
            }
            Message::Sash(event) => {
                self.palette.apply_sash(event);
                Task::none()
            }
            Message::WindowResized(height) => {
                self.palette.set_window_height(height);
                Task::none()
            }
            Message::Noop => Task::none(),
            Message::CommandRun(id) => {
                let before = self.palette.preview_offset();
                self.palette.run_command_at(
                    self.palette
                        .command_hits()
                        .iter()
                        .position(|hit| hit.id == id)
                        .unwrap_or(0),
                );
                let mut tasks = vec![self.sync_preview_scroll(before)];
                if self.palette.take_popout_request() {
                    tasks.push(self.pop_out());
                }
                Task::batch(tasks)
            }
            Message::PreviewScrolled(y) => {
                self.palette.set_preview_offset(y);
                Task::none()
            }
            Message::Key(key) => {
                let was = self.palette.visible();
                let before = self.palette.clipboard().to_string();
                let offset_before = self.palette.preview_offset();
                self.palette.handle_key(key);
                let clip = self.palette.clipboard().to_string();
                let mut tasks = Vec::new();
                if clip != before && !clip.is_empty() {
                    tasks.push(iced::clipboard::write(clip));
                }
                if was != self.palette.visible() {
                    tasks.push(self.sync_window());
                }
                if self.palette.take_popout_request() {
                    tasks.push(self.pop_out());
                }
                tasks.push(self.sync_preview_scroll(offset_before));
                // Escape takes the caret out of a field, also when it only
                // emptied the search.
                if self.palette.typing_in().is_some() {
                    tasks.push(iced::widget::operation::focus(crate::view::typing_id()));
                }
                Task::batch(tasks)
            }
        }
    }

    fn sync_preview_scroll(&self, before: f32) -> Task<Message> {
        let y = self.palette.preview_offset();
        if (y - before).abs() < f32::EPSILON {
            return Task::none();
        }
        iced::widget::operation::scroll_to(
            iced::widget::Id::from(Palette::PREVIEW_SCROLL_ID),
            iced::widget::scrollable::AbsoluteOffset { x: 0.0, y },
        )
    }

    fn sync_window(&mut self) -> Task<Message> {
        // While the board is popped out, that window is the surface: hiding
        // closes it, and nothing maps the overlay.
        if let Some(pop) = self.popout_id {
            if self.palette.visible() {
                return Task::none();
            }
            self.popout_id = None;
            self.opening_popout = None;
            return window::close(pop);
        }
        match overlay_action(self.palette.visible(), self.mapped()) {
            OverlayAction::Open => self.open_window(),
            OverlayAction::Close => {
                self.place_tries = 0;
                self.opening = None;
                match self.window_id.take() {
                    Some(id) => window::close(id),
                    None => Task::none(),
                }
            }
            OverlayAction::Place => {
                self.place_tries = 20;
                self.try_place();
                Task::none()
            }
            OverlayAction::Idle => Task::none(),
        }
    }

    fn open_window(&mut self) -> Task<Message> {
        self.place_tries = 20;
        let (id, open) = window::open(board_window());
        self.window_id = Some(id);
        self.opening = Some(id);
        open.map(|id| Message::WindowId(Some(id)))
    }

    /// First mapped surface: pop-out when `VISSUE_HUD_WINDOW=1`, else overlay.
    fn boot_window(&mut self) -> Task<Message> {
        if window_mode() {
            self.pop_out()
        } else {
            self.open_window()
        }
    }

    fn mapped(&self) -> bool {
        self.window_id.is_some()
    }

    /// Open the board in a decorated window and take the overlay down. A
    /// second request while one is open does nothing.
    fn pop_out(&mut self) -> Task<Message> {
        if self.popout_id.is_some() {
            return Task::none();
        }
        let mut tasks = Vec::new();
        self.place_tries = 0;
        self.opening = None;
        if let Some(id) = self.window_id.take() {
            tasks.push(window::close(id));
        }
        self.palette.show();
        let (id, open) = window::open(popout_window());
        self.popout_id = Some(id);
        self.opening_popout = Some(id);
        tasks.push(open.map(|id| Message::WindowId(Some(id))));
        Task::batch(tasks)
    }

    fn try_place(&mut self) {
        if self.place_tries == 0 {
            return;
        }
        if crate::place::place_overlay() || !crate::place::sway_available() {
            self.place_tries = 0;
        } else {
            self.place_tries = self.place_tries.saturating_sub(1);
        }
    }

    fn activate_if_ready(&mut self) -> Task<Message> {
        if self.activating
            || self.activate_tries == 0
            || self.opening.is_some()
            || self.popout_id.is_some()
        {
            return Task::none();
        }
        let Some(tok) = self.palette.pending_token().map(str::to_string) else {
            return Task::none();
        };
        let Some(id) = self.window_id else {
            return Task::none();
        };
        self.activating = true;
        self.activate_tries = self.activate_tries.saturating_sub(1);
        window::run(id, move |win| crate::wlactivate::activate(win, &tok))
            .map(Message::ActivationApplied)
    }
}

/// The app id of the pop-out, so a compositor rule on the overlay's id
/// leaves it a normal window.
pub const POPOUT_APP_ID: &str = "me.rgoswami.vissue-hud.window";

/// `VISSUE_HUD_WINDOW=1` boots [`popout_window`] instead of the overlay.
pub const HUD_WINDOW_ENV: &str = "VISSUE_HUD_WINDOW";

/// True when the process asked for a decorated window at boot.
#[must_use]
pub fn window_mode() -> bool {
    match process_env::var(HUD_WINDOW_ENV) {
        Ok(v) => v.trim() == "1",
        Err(_) => false,
    }
}

/// The pop-out: a decorated window at the compositor's own level, the size
/// of the overlay, that the window manager places and stacks like any other.
pub fn popout_window() -> window::Settings {
    let boot = icedtea::app::Boot::new("vissue", POPOUT_APP_ID)
        .decorations(true)
        .size(HUD_W, HUD_H)
        .min_size(360.0, 420.0);
    icedtea::app::bootstrap(&boot).window
}

/// Undecorated always-on-top overlay. Sway is told to float it over IPC.
pub fn board_window() -> window::Settings {
    let boot = icedtea::app::Boot::new("vissue", crate::place::OVERLAY_APP_ID)
        .overlay()
        .size(HUD_W, HUD_H)
        .min_size(360.0, 420.0);
    icedtea::app::bootstrap(&boot).window
}

/// First paint via core, attach unless `--offline`, then the iced loop.
///
/// # Errors
///
/// Returns an error if the vault cannot be opened, attach reload fails, or
/// the iced application cannot start.
pub fn run(opts: BootOpts) -> anyhow::Result<()> {
    let mut palette = Palette::open_core(opts.layout, opts.agent)?;
    palette.attach(&opts.socket, opts.offline, &attach::hud_hooks())?;
    if opts.visible {
        palette.show();
    } else {
        palette.hide();
    }
    apply_boot_token(&mut palette, opts.visible);
    crate::log::info(&format!(
        "hud start log={} status={}",
        crate::log::path().display(),
        palette.status_line()
    ));
    run_iced(palette).map_err(|err| anyhow::anyhow!("{err}"))
}

/// Take compositor env tokens at owner boot. Stash a legal token when the
/// first window will map; always unset both vars.
fn apply_boot_token(palette: &mut Palette, visible: bool) {
    let tok = summon::take_env_token();
    if visible {
        palette.stash_token(tok);
    }
}

fn run_iced(palette: Palette) -> iced::Result {
    icedtea::typo::install_platform_faces();
    let cell = std::sync::Mutex::new(Some(palette));
    iced::daemon(
        move || {
            let palette = cell.lock().expect("boot").take().expect("boot once");
            boot(palette)
        },
        update,
        view,
    )
    .subscription(subscription)
    .theme(|_: &HudApp, _| theme::theme())
    .title(|_: &HudApp, _| "vissue".to_string())
    .default_font(icedtea::typo::UI)
    .settings(iced::Settings {
        default_text_size: Pixels::from(icedtea::typo::BODY),
        default_font: icedtea::typo::UI,
        ..Default::default()
    })
    .run()
}

fn boot(palette: Palette) -> (HudApp, Task<Message>) {
    let visible = palette.visible();
    let mut app = HudApp::from_palette(palette);
    app.tray_quit = crate::tray::start();
    let task = if visible {
        app.boot_window()
    } else {
        Task::none()
    };
    (app, task)
}

fn update(app: &mut HudApp, message: Message) -> Task<Message> {
    app.update(message)
}

fn view(app: &HudApp, _id: window::Id) -> Element<'_, Message> {
    crate::view::view(&app.palette)
}

/// What the overlay window should do for a visibility change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OverlayAction {
    Open,
    Close,
    Place,
    Idle,
}

fn overlay_action(visible: bool, mapped: bool) -> OverlayAction {
    match (visible, mapped) {
        (true, false) => OverlayAction::Open,
        (false, true) => OverlayAction::Close,
        (true, true) => OverlayAction::Place,
        (false, false) => OverlayAction::Idle,
    }
}

fn subscription(_app: &HudApp) -> Subscription<Message> {
    Subscription::batch([
        event::listen_with(|event, status, id| match event {
            Event::Keyboard(event) => pressed(event, status),
            Event::Window(window::Event::CloseRequested) => Some(Message::Close(id)),
            Event::Window(window::Event::Closed) => Some(Message::Closed(id)),
            _ => None,
        }),
        time::every(Duration::from_millis(50)).map(|_| Message::Tick),
        icedtea::layout::listen_sash()
            .map(|drive| Message::Sash(drive.into_event(icedtea::layout::Axis::Vertical))),
        iced::window::resize_events().map(|(_, size)| Message::WindowResized(size.height)),
    ])
}

/// The board's message for a key press. A field keeps what it took, all but
/// the keys the board answers everywhere.
fn pressed(event: keyboard::Event, status: event::Status) -> Option<Message> {
    // `modified_key` is the key with Shift in it. The plain `key` is `d` for a
    // `D` and `/` for a `?`, and those are bound to other actions.
    let keyboard::Event::KeyPressed {
        modified_key: key,
        modifiers,
        ..
    } = event
    else {
        return None;
    };
    if status == event::Status::Captured && !is_nav_key(&key) {
        return None;
    }
    // Shift is part of a chord, as on the terminal board. A character with
    // another modifier held belongs to somebody else.
    if matches!(key, Key::Character(_))
        && (modifiers.control() || modifiers.alt() || modifiers.logo())
    {
        return None;
    }
    map_key(key)
}

fn is_nav_key(key: &Key) -> bool {
    matches!(
        key,
        Key::Named(Named::Escape | Named::Enter | Named::ArrowUp | Named::ArrowDown | Named::Tab)
    )
}

fn map_key(key: Key) -> Option<Message> {
    match key.as_ref() {
        Key::Named(Named::Enter) => Some(Message::Key(PaletteKey::Enter)),
        Key::Named(Named::Escape) => Some(Message::Key(PaletteKey::Esc)),
        Key::Named(Named::ArrowUp) => Some(Message::Key(PaletteKey::Up)),
        Key::Named(Named::ArrowDown) => Some(Message::Key(PaletteKey::Down)),
        Key::Named(Named::Backspace) => Some(Message::Key(PaletteKey::Backspace)),
        Key::Named(Named::Space) => Some(Message::Key(PaletteKey::Space)),
        Key::Named(Named::Tab) => Some(Message::Key(PaletteKey::Tab)),
        Key::Character(c) => {
            let mut chars = c.chars();
            let first = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            Some(Message::Key(PaletteKey::Char(first)))
        }
        _ => None,
    }
}

// Keep Font in scope so a missing FACE constant fails here, not in view.
const _: Font = theme::FACE;

#[cfg(test)]
mod tests {
    use super::*;
    use vissue_core::config::{DEFAULT_PREFIX, Layout};

    fn empty_app() -> (tempfile::TempDir, HudApp) {
        let dir = tempfile::tempdir().expect("tempdir");
        let layout = Layout::new(dir.path(), DEFAULT_PREFIX);
        std::fs::create_dir_all(layout.projects_dir()).expect("projects dir");
        let mut palette = Palette::open_core(layout, "close".into()).expect("open");
        palette.show();
        (dir, HudApp::from_palette(palette))
    }

    /// A press as the toolkit reports it: what the key types alone, and what
    /// it types with `held` down.
    fn press(alone: &str, typed: &str, held: keyboard::Modifiers) -> keyboard::Event {
        keyboard::Event::KeyPressed {
            key: Key::Character(alone.into()),
            modified_key: Key::Character(typed.into()),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: held,
            text: Some(typed.into()),
            repeat: false,
        }
    }

    /// The board on a screen without a window: the view is laid out, its
    /// widgets get each event first, and the messages go back into the app.
    struct Screen {
        _dir: tempfile::TempDir,
        app: HudApp,
        renderer: iced::Renderer,
        tree: iced::advanced::widget::Tree,
    }

    impl Screen {
        /// On the project list, with one ticket in the only project.
        fn new() -> Self {
            use iced::advanced::renderer::Headless;

            let dir = tempfile::tempdir().expect("tempdir");
            let layout = Layout::new(dir.path(), DEFAULT_PREFIX);
            std::fs::create_dir_all(layout.projects_dir()).expect("projects dir");
            vissue_core::ops::create(
                &layout,
                "atlas",
                "Parse the header",
                vissue_core::ops::CreateOpts::default(),
            )
            .expect("create");
            let mut palette = Palette::open_core(layout, "screen".into()).expect("open");
            palette.show();
            let renderer = tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("runtime")
                .block_on(iced::Renderer::new(
                    Font::DEFAULT,
                    Pixels(14.0),
                    Some("tiny-skia"),
                ))
                .expect("the software renderer");
            Self {
                _dir: dir,
                app: HudApp::from_palette(palette),
                renderer,
                tree: iced::advanced::widget::Tree::empty(),
            }
        }

        /// The same, with the project open.
        fn in_the_project() -> Self {
            let mut screen = Self::new();
            screen.app.palette.enter_project("atlas");
            screen
        }

        /// Press one key. The status says whether a widget took it.
        fn send(&mut self, press: keyboard::Event) -> event::Status {
            use iced::advanced::{Layout as Place, Shell, clipboard, layout::Limits};

            let size = iced::Size::new(HUD_W, HUD_H);
            let mut messages = Vec::new();
            let status = {
                let mut board = crate::view::view(&self.app.palette);
                self.tree.diff(board.as_widget());
                let node = board.as_widget_mut().layout(
                    &mut self.tree,
                    &self.renderer,
                    &Limits::new(iced::Size::ZERO, size),
                );
                let mut shell = Shell::new(&mut messages);
                board.as_widget_mut().update(
                    &mut self.tree,
                    &Event::Keyboard(press.clone()),
                    Place::new(&node),
                    iced::mouse::Cursor::Unavailable,
                    &self.renderer,
                    &mut clipboard::Null,
                    &mut shell,
                    &iced::Rectangle::with_size(size),
                );
                shell.event_status()
            };
            messages.extend(pressed(press, status));
            for message in messages {
                let _ = self.app.update(message);
            }
            status
        }

        fn key(&mut self, typed: &str) -> event::Status {
            self.send(press(typed, typed, keyboard::Modifiers::empty()))
        }

        fn named(&mut self, key: Named) -> event::Status {
            let keyboard::Event::KeyPressed {
                physical_key,
                location,
                modifiers,
                repeat,
                ..
            } = press("", "", keyboard::Modifiers::empty())
            else {
                unreachable!("press makes a key press");
            };
            self.send(keyboard::Event::KeyPressed {
                key: Key::Named(key),
                modified_key: Key::Named(key),
                physical_key,
                location,
                modifiers,
                text: None,
                repeat,
            })
        }
    }

    #[test]
    fn a_field_has_the_caret_from_the_frame_it_appears_in() {
        use crate::palette::Focus;

        for (key, field) in [
            ("n", Focus::Note),
            ("d", Focus::Deed),
            ("a", Focus::Add),
            ("/", Focus::Search),
        ] {
            let mut screen = Screen::in_the_project();
            assert_eq!(screen.key(key), event::Status::Ignored);
            assert_eq!(screen.app.palette.typing_in(), Some(field));

            for typed in ["K", "e"] {
                let status = screen.key(typed);
                assert_eq!(status, event::Status::Captured, "no caret in {field:?}");
            }
            let palette = &screen.app.palette;
            let draft = match field {
                Focus::Note => palette.note_draft().unwrap_or_default(),
                Focus::Deed => palette.deed_draft().unwrap_or_default(),
                Focus::Add => palette.add_draft(),
                _ => palette.query(),
            };
            assert_eq!(draft, "Ke", "{field:?}");
        }
    }

    #[test]
    fn a_key_of_the_board_does_not_land_in_the_search_field() {
        let mut screen = Screen::in_the_project();
        for key in ["j", "2", "?"] {
            assert_eq!(screen.key(key), event::Status::Ignored, "{key}");
        }
        // The board is painted anew behind the help.
        screen.named(Named::Escape);
        assert_eq!(screen.key("1"), event::Status::Ignored);
        assert_eq!(screen.app.palette.query(), "");
        assert_eq!(screen.app.palette.filter(), BoardFilter::Ready);

        // Enter hands the keys back.
        screen.key("/");
        screen.key("h");
        screen.named(Named::Enter);
        assert_eq!(screen.key("2"), event::Status::Ignored);
        assert_eq!(screen.app.palette.query(), "h");
        assert_eq!(screen.app.palette.filter(), BoardFilter::List);
    }

    #[test]
    fn enter_in_a_field_is_answered_once() {
        let mut screen = Screen::in_the_project();
        for key in ["n", "K", "e", "p", "t"] {
            screen.key(key);
        }
        screen.named(Named::Enter);
        let palette = &screen.app.palette;
        assert_eq!(palette.typing_in(), None);
        assert_eq!(palette.note_draft(), None, "the note is saved");
        assert_eq!(
            palette.detail_tab(),
            DetailTab::Notes,
            "a second Enter turned the tab away from the note"
        );
    }

    #[test]
    fn an_emptied_search_field_still_takes_the_next_letter() {
        use crate::palette::Focus;

        // From the project list, where an empty search has nothing to show.
        let mut screen = Screen::new();
        screen.key("/");
        screen.key("h");
        screen.named(Named::Backspace);
        assert_eq!(screen.app.palette.query(), "");
        assert_eq!(screen.app.palette.typing_in(), Some(Focus::Search));
        screen.key("o");
        assert_eq!(screen.app.palette.query(), "o");

        // Escape empties the field and the caret has to come back to it.
        let refocus = screen.app.update(Message::Key(PaletteKey::Esc));
        assert_eq!(screen.app.palette.query(), "");
        assert_eq!(refocus.units(), 1);
        let left = screen.app.update(Message::Key(PaletteKey::Esc));
        assert_eq!(screen.app.palette.typing_in(), None);
        assert_eq!(left.units(), 0);
    }

    #[test]
    fn a_shifted_key_runs_the_action_of_the_character_it_types() {
        use crate::palette::Focus;
        use keyboard::Modifiers;

        for (alone, typed) in [
            ("d", "D"),
            ("x", "X"),
            ("r", "R"),
            ("j", "J"),
            ("k", "K"),
            ("p", "P"),
            ("/", "?"),
            (";", ":"),
            // `/` is a shifted `7` on many keyboards.
            ("7", "/"),
        ] {
            let message = pressed(
                press(alone, typed, Modifiers::SHIFT),
                event::Status::Ignored,
            );
            let Some(Message::Key(PaletteKey::Char(got))) = message else {
                panic!("Shift+{alone} is {message:?}");
            };
            assert_eq!(got.to_string(), typed);
        }

        let (_dir, mut app) = empty_app();
        let help = pressed(press("/", "?", Modifiers::SHIFT), event::Status::Ignored);
        let _ = app.update(help.expect("a message"));
        assert_eq!(app.palette.focus(), Focus::Help);
    }

    #[test]
    fn a_chord_of_another_program_is_not_a_board_key() {
        use keyboard::Modifiers;

        for held in [
            Modifiers::CTRL,
            Modifiers::ALT,
            Modifiers::LOGO,
            Modifiers::CTRL | Modifiers::SHIFT,
        ] {
            let copy = pressed(press("c", "c", held), event::Status::Ignored);
            assert!(copy.is_none(), "{held:?}+c is {copy:?}");
        }
        let plain = pressed(press("c", "c", Modifiers::empty()), event::Status::Ignored);
        assert!(matches!(plain, Some(Message::Key(PaletteKey::Char('c')))));
        let typed_into_a_field =
            pressed(press("c", "c", Modifiers::empty()), event::Status::Captured);
        assert!(typed_into_a_field.is_none());
    }

    #[test]
    fn a_hidden_overlay_does_not_quit_on_window_close() {
        let (_dir, mut app) = empty_app();
        assert!(app.close_exits());
        app.palette.hide();
        assert!(!app.close_exits());
    }

    #[test]
    fn hide_closes_the_overlay_window() {
        assert_eq!(overlay_action(false, true), OverlayAction::Close);
        assert_eq!(overlay_action(true, false), OverlayAction::Open);
        assert_eq!(overlay_action(true, true), OverlayAction::Place);
        assert_eq!(overlay_action(false, false), OverlayAction::Idle);
        let src = include_str!("app.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap();
        assert!(prod.contains("window::close"));
        assert!(prod.contains("iced::daemon"));
        assert!(prod.contains("window::Event::Closed"));
        assert!(prod.contains("Message::Closed(id)"));
        assert!(prod.contains("wlactivate::activate"));
        assert!(!prod.contains("let _ = tok"));
        assert!(!prod.contains("gain_focus"));
        assert!(!prod.contains("Mode::Hidden"));
        assert!(!prod.contains("set_mode"));
    }

    #[test]
    fn production_app_applies_xdg_activation() {
        let src = include_str!("app.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap();
        assert!(prod.contains("wlactivate::activate"));
        assert!(prod.contains("Message::ActivationApplied"));
        assert!(prod.contains("take_env_token"));
        assert!(prod.contains("apply_boot_token"));
        assert!(!prod.contains("let _ = tok"));
        assert!(!prod.contains("gain_focus"));
    }

    #[test]
    fn boot_token_stashes_when_visible() {
        let _guard = crate::env_lock();
        crate::wlactivate::set_activation_vars("boot-tok", "startup");
        let (_dir, mut app) = empty_app();
        apply_boot_token(&mut app.palette, true);
        assert_eq!(app.palette.pending_token(), Some("boot-tok"));
        assert!(std::env::var("XDG_ACTIVATION_TOKEN").is_err());
        assert!(std::env::var("DESKTOP_STARTUP_ID").is_err());
        let app = HudApp::from_palette(app.palette);
        assert_eq!(app.activate_tries, ACTIVATE_TRIES);
        assert_eq!(app.palette.pending_token(), Some("boot-tok"));
    }

    #[test]
    fn boot_token_unsets_when_hidden() {
        let _guard = crate::env_lock();
        crate::wlactivate::set_activation_vars("boot-tok", "startup");
        let (_dir, mut app) = empty_app();
        app.palette.hide();
        apply_boot_token(&mut app.palette, false);
        assert_eq!(app.palette.pending_token(), None);
        assert!(std::env::var("XDG_ACTIVATION_TOKEN").is_err());
        assert!(std::env::var("DESKTOP_STARTUP_ID").is_err());
        let app = HudApp::from_palette(app.palette);
        assert_eq!(app.activate_tries, 0);
    }

    #[test]
    fn activation_applied_true_clears_token() {
        let (_dir, mut app) = empty_app();
        app.palette.apply_summon(&crate::summon::SummonRequest {
            action: crate::summon::SummonAction::Show,
            token: Some("tok".into()),
        });
        app.activate_tries = ACTIVATE_TRIES;
        assert_eq!(app.palette.pending_token(), Some("tok"));
        let _ = app.update(Message::ActivationApplied(false));
        assert_eq!(app.palette.pending_token(), Some("tok"));
        let _ = app.update(Message::ActivationApplied(true));
        assert_eq!(app.palette.pending_token(), None);
        assert_eq!(app.activate_tries, 0);
    }

    #[test]
    fn a_stale_window_id_after_hide_does_not_count_as_mapped() {
        let (_dir, mut app) = empty_app();
        let id = window::Id::unique();
        app.opening = Some(id);
        let _ = app.update(Message::WindowId(Some(id)));
        assert!(app.mapped());
        app.palette.hide();
        let _ = app.sync_window();
        assert!(!app.mapped());
        let _ = app.update(Message::WindowId(Some(id)));
        assert!(
            !app.mapped(),
            "a late open completion must not restore a closed surface"
        );
        app.palette.show();
        assert_eq!(
            overlay_action(app.palette.visible(), app.mapped()),
            OverlayAction::Open
        );
    }

    #[test]
    fn closed_while_hidden_clears_mapped_state() {
        let (_dir, mut app) = empty_app();
        let id = window::Id::unique();
        app.opening = Some(id);
        let _ = app.update(Message::WindowId(Some(id)));
        assert!(app.mapped());
        app.palette.hide();
        assert!(!app.close_exits());
        let _ = app.update(Message::Closed(id));
        assert!(!app.mapped());
        app.palette.show();
        assert_eq!(
            overlay_action(app.palette.visible(), app.mapped()),
            OverlayAction::Open
        );
    }

    #[test]
    fn pop_out_takes_the_overlay_down_and_its_close_hides_the_hud() {
        let (_dir, mut app) = empty_app();
        let id = window::Id::unique();
        app.opening = Some(id);
        let _ = app.update(Message::WindowId(Some(id)));
        app.palette.show();
        assert!(app.mapped());
        let _ = app.pop_out();
        assert!(!app.mapped(), "the overlay goes down");
        let pop = app.popout_id.expect("a pop-out window");
        assert!(app.palette.visible());
        // A second request while one is open opens nothing new.
        let _ = app.pop_out();
        assert_eq!(app.popout_id, Some(pop));
        // The compositor closes the pop-out: the HUD hides and stays.
        let _ = app.update(Message::Close(pop));
        assert!(app.popout_id.is_none());
        assert!(!app.palette.visible());
        assert!(
            !app.close_exits(),
            "closing the pop-out does not leave the process"
        );
        let _ = app.update(Message::Closed(pop));
        assert!(!app.mapped());
    }

    #[test]
    fn window_env_boots_the_pop_out_not_the_overlay() {
        let _guard = crate::env_lock();
        process_env::clear_override(HUD_WINDOW_ENV);
        assert!(!window_mode());

        let (_dir, mut overlay_app) = empty_app();
        let _ = overlay_app.boot_window();
        assert!(
            overlay_app.window_id.is_some(),
            "unset env still maps the overlay"
        );
        assert!(
            overlay_app.popout_id.is_none(),
            "unset env must not map the pop-out"
        );
        let overlay = board_window();
        assert!(!overlay.decorations);
        assert_eq!(overlay.level, iced::window::Level::AlwaysOnTop);

        process_env::override_var(HUD_WINDOW_ENV, Some("1"));
        assert!(window_mode());
        let (_dir, mut app) = empty_app();
        let _ = app.boot_window();
        assert!(
            app.popout_id.is_some(),
            "VISSUE_HUD_WINDOW=1 maps the pop-out"
        );
        assert!(
            app.window_id.is_none(),
            "window mode must not also map the overlay"
        );
        let pop = popout_window();
        assert!(pop.decorations, "the pop-out is a managed window");
        assert_eq!(pop.level, iced::window::Level::Normal);
        #[cfg(target_os = "linux")]
        {
            assert_eq!(pop.platform_specific.application_id, POPOUT_APP_ID);
            assert_eq!(
                overlay.platform_specific.application_id,
                crate::place::OVERLAY_APP_ID,
                "the overlay Boot is unchanged when window mode is on"
            );
        }
        process_env::clear_override(HUD_WINDOW_ENV);
    }
}
