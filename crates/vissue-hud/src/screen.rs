//! The board on a screen without a window, for the tests: the view is laid out,
//! its widgets get each event first, and their messages go back into the app.

use iced::advanced::renderer::Headless;
use iced::advanced::widget::operation::Scrollable;
use iced::advanced::widget::{Operation, Tree};
use iced::advanced::{Layout as Place, Shell, clipboard, layout};
use iced::event::{self, Event};
use iced::keyboard::{self, Key, key::Named};
use iced::mouse::{self, Cursor};
use iced::widget::Id;
use iced::{Font, Pixels, Point, Rectangle, Size, Vector};
use vissue_core::config::{DEFAULT_PREFIX, Layout};
use vissue_core::ops::{self, CreateOpts};

use crate::app::{HudApp, Message, pressed};
use crate::palette::Palette;

/// The size of the overlay.
const SIZE: Size = Size::new(960.0, 760.0);

/// A press as the toolkit reports it: what the key types alone, and what it
/// types with `held` down.
pub(crate) fn press(alone: &str, typed: &str, held: keyboard::Modifiers) -> keyboard::Event {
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

/// A renderer that needs neither a window nor a graphics card.
pub(crate) fn renderer() -> iced::Renderer {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime")
        .block_on(iced::Renderer::new(
            Font::DEFAULT,
            Pixels(14.0),
            Some("tiny-skia"),
        ))
        .expect("the software renderer")
}

/// Height that `face` takes in a column this wide when nothing cuts it off.
pub(crate) fn natural_height(
    mut face: iced::Element<'_, Message>,
    width: f32,
    renderer: &iced::Renderer,
) -> f32 {
    let mut tree = Tree::new(face.as_widget());
    let room = layout::Limits::new(Size::ZERO, Size::new(width, f32::INFINITY));
    face.as_widget_mut()
        .layout(&mut tree, renderer, &room)
        .size()
        .height
}

pub(crate) struct Screen {
    _dir: tempfile::TempDir,
    pub(crate) app: HudApp,
    renderer: iced::Renderer,
    tree: Tree,
}

impl Screen {
    /// On the project list, with one project that holds these tickets.
    pub(crate) fn over(titles: &[&str]) -> Self {
        let tickets: Vec<_> = titles.iter().map(|title| ("atlas", *title)).collect();
        Self::with(&tickets)
    }

    /// On the project list, with these projects of one ticket each.
    pub(crate) fn over_projects(names: &[&str]) -> Self {
        let tickets: Vec<_> = names.iter().map(|name| (*name, "Parse it")).collect();
        Self::with(&tickets)
    }

    fn with(tickets: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let layout = Layout::new(dir.path(), DEFAULT_PREFIX);
        std::fs::create_dir_all(layout.projects_dir()).expect("projects dir");
        for (project, title) in tickets {
            ops::create(&layout, project, title, CreateOpts::default()).expect("create");
        }
        let mut palette = Palette::open_core(layout, "screen".into()).expect("open");
        palette.show();
        Self {
            _dir: dir,
            app: HudApp::from_palette(palette),
            renderer: renderer(),
            tree: Tree::empty(),
        }
    }

    /// On the project list, with one ticket.
    pub(crate) fn new() -> Self {
        Self::over(&["Parse the header"])
    }

    /// The same, with the project open.
    pub(crate) fn in_the_project() -> Self {
        let mut screen = Self::new();
        screen.app.palette.enter_project("atlas");
        screen
    }

    /// Press one key. The status says whether a widget took it.
    pub(crate) fn send(&mut self, press: keyboard::Event) -> event::Status {
        let event = Event::Keyboard(press.clone());
        let (status, mut messages) = self.deliver(&event, Cursor::Unavailable);
        messages.extend(pressed(press, status));
        self.apply(messages);
        status
    }

    /// Turn the wheel over the list, this many lines down.
    pub(crate) fn wheel(&mut self, lines: f32) {
        let turn = Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Lines { x: 0.0, y: -lines },
        });
        let over_the_list = Cursor::Available(Point::new(300.0, 200.0));
        let (_, messages) = self.deliver(&turn, over_the_list);
        self.apply(messages);
    }

    fn apply(&mut self, messages: Vec<Message>) {
        for message in messages {
            let _ = self.app.update(message);
        }
    }

    /// Lay the board out and give its widgets one event.
    fn deliver(&mut self, event: &Event, cursor: Cursor) -> (event::Status, Vec<Message>) {
        let mut messages = Vec::new();
        let mut board = crate::view::view(&self.app.palette);
        self.tree.diff(board.as_widget());
        let node = board.as_widget_mut().layout(
            &mut self.tree,
            &self.renderer,
            &layout::Limits::new(Size::ZERO, SIZE),
        );
        let mut shell = Shell::new(&mut messages);
        board.as_widget_mut().update(
            &mut self.tree,
            event,
            Place::new(&node),
            cursor,
            &self.renderer,
            &mut clipboard::Null,
            &mut shell,
            &Rectangle::with_size(SIZE),
        );
        let status = shell.event_status();
        (status, messages)
    }

    pub(crate) fn key(&mut self, typed: &str) -> event::Status {
        self.send(press(typed, typed, keyboard::Modifiers::empty()))
    }

    pub(crate) fn named(&mut self, key: Named) -> event::Status {
        let mut event = press("", "", keyboard::Modifiers::empty());
        if let keyboard::Event::KeyPressed {
            key: alone,
            modified_key: typed,
            text,
            ..
        } = &mut event
        {
            *alone = Key::Named(key);
            *typed = Key::Named(key);
            *text = None;
        }
        self.send(event)
    }

    /// Every text on the screen, in the order of the view, with the part of it
    /// that no pane cuts off.
    pub(crate) fn texts(&mut self) -> Vec<(String, Rectangle)> {
        let mut board = crate::view::view(&self.app.palette);
        self.tree.diff(board.as_widget());
        let node = board.as_widget_mut().layout(
            &mut self.tree,
            &self.renderer,
            &layout::Limits::new(Size::ZERO, SIZE),
        );
        let mut texts = Texts {
            seen: Vec::new(),
            pane: Rectangle::with_size(SIZE),
            inner: None,
        };
        board.as_widget_mut().operate(
            &mut self.tree,
            Place::new(&node),
            &self.renderer,
            &mut texts,
        );
        texts.seen
    }
}

struct Texts {
    seen: Vec<(String, Rectangle)>,
    /// What is left of the screen inside the panes around the widget at hand.
    pane: Rectangle,
    /// The pane whose content comes next.
    inner: Option<Rectangle>,
}

impl Operation for Texts {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        let outer = self.pane;
        if let Some(inner) = self.inner.take() {
            self.pane = outer.intersection(&inner).unwrap_or_default();
        }
        operate(self);
        self.pane = outer;
    }

    fn container(&mut self, _id: Option<&Id>, bounds: Rectangle) {
        self.inner = Some(bounds);
    }

    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        bounds: Rectangle,
        _content: Rectangle,
        _translation: Vector,
        _state: &mut dyn Scrollable,
    ) {
        self.inner = Some(bounds);
    }

    fn text(&mut self, _id: Option<&Id>, bounds: Rectangle, text: &str) {
        if let Some(seen) = self.pane.intersection(&bounds) {
            self.seen.push((text.to_string(), seen));
        }
    }
}
