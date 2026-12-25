//! A list that comes on the screen with its selected row in sight.
//!
//! The toolkit's list scrolls to the selected row when the selection moves. One
//! that is built anew stands at its top, wherever the selection is: after a
//! search, the help, the preview key, or a hidden board. One that gets other
//! rows keeps the offset of the rows before them.

use iced::advanced::widget::operation::Scrollable;
use iced::advanced::widget::operation::scrollable::AbsoluteOffset;
use iced::advanced::widget::{Id, Operation, Tree, Widget, tree};
use iced::advanced::{Clipboard, Layout, Shell, layout, mouse, overlay, renderer};
use iced::{Element, Event, Length, Rectangle, Size, Theme, Vector};
use icedtea::collection::scroll_to_show;

use crate::app::Message;

/// Where a list starts.
pub(crate) struct Start {
    /// Names the rows. Under another name the list starts anew.
    pub(crate) rows: String,
    /// How far down the list was when these rows were last on the screen.
    pub(crate) scroll: f32,
    /// Top and height of the selected row.
    pub(crate) selected: Option<(f32, f32)>,
}

/// `list` with its first layout at `start`, and at the top or as far down as the
/// selected row needs.
pub(crate) fn starting_at<'a>(list: Element<'a, Message>, start: Start) -> Element<'a, Message> {
    Element::new(StartingAt { list, start })
}

struct StartingAt<'a> {
    list: Element<'a, Message>,
    start: Start,
}

/// Name of the rows that the list has started with.
#[derive(Default)]
struct Started(Option<String>);

/// Scrolls the one list it is sent into.
impl Operation for Start {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }

    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        bounds: Rectangle,
        _content: Rectangle,
        _translation: Vector,
        state: &mut dyn Scrollable,
    ) {
        let scroll = match self.selected {
            Some((top, height)) => scroll_to_show(self.scroll, bounds.height, top, height),
            None => self.scroll,
        };
        state.scroll_to(AbsoluteOffset {
            x: None,
            y: Some(scroll),
        });
    }
}

impl Widget<Message, Theme, iced::Renderer> for StartingAt<'_> {
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let list = self.list.as_widget_mut();
        let inner = &mut tree.children[0];
        let node = list.layout(inner, renderer, limits);
        let started = tree.state.downcast_mut::<Started>();
        if started.0.as_ref() == Some(&self.start.rows) {
            return node;
        }
        started.0 = Some(self.start.rows.clone());
        // The first layout tells how much of the list fits, the second one
        // builds the rows that are in sight from there.
        list.operate(inner, Layout::new(&node), renderer, &mut self.start);
        list.layout(inner, renderer, limits)
    }

    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<Started>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(Started::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.list)]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.list));
    }

    fn size(&self) -> Size<Length> {
        self.list.as_widget().size()
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn Operation,
    ) {
        self.list
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &iced::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        self.list.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        self.list.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.list.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &iced::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, iced::Renderer>> {
        self.list.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}
