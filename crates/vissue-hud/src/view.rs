//! Board face on icedtea constructors. Drawing only; logic lives in [`crate::palette`].

use std::sync::LazyLock;

use iced::advanced::graphics::text::Paragraph;
use iced::advanced::text::Paragraph as _;
use iced::widget::{Id, Space, button, column, container, mouse_area, row, text};
use iced::{Alignment, Element, Fill, Length};
use icedtea::a11y::{A11y, Role};
use icedtea::collection::Tabs;
use icedtea::i18n::Direction;
use icedtea::icon::Icons;
use icedtea::theme::Tokens;
use icedtea::toast::ToastKind;
use icedtea::typo::FontFace;
use icedtea::variant::Variant;
use icedtea::widget;

use crate::app::Message;
use crate::keys::KeyMap;
use crate::list_start::{Start, starting_at};
use crate::palette::{
    BoardFilter, BoardRow, CommandHit, DetailTab, Focus, HudItem, Palette, TreeRow, finished,
};
use crate::theme;

/// Board face. Hidden state draws nothing so a closed overlay is empty.
pub fn view(palette: &Palette) -> Element<'_, Message> {
    if !palette.visible() {
        return Space::new().width(0).height(0).into();
    }
    let tea = theme::tokens();
    if palette.focus() == Focus::Help {
        return help_overlay(palette, tea);
    }
    if palette.focus() == Focus::Palette {
        return command_overlay(palette, tea);
    }

    let mut pane = column![header(palette, tea), actions(palette, tea)]
        .spacing(10)
        .padding([14, 16]);

    if palette.browsing() {
        pane = pane.push(project_browser(palette, tea));
    } else {
        let sections = palette.sections();
        if sections.is_empty() {
            pane = pane.push(icedtea::pattern::status_page(
                empty_copy(palette),
                empty_hint(palette),
                None,
                tea,
                A11y::new("empty", Role::Status),
            ));
        } else {
            pane = pane.push(task_board(palette, tea));
        }
        if sections.is_empty() && palette.painted_id().is_some() {
            pane = pane.push(detail_panel(palette, tea));
        }
    }

    if palette.note_draft().is_some() {
        pane = pane.push(note_bar(palette, tea));
    }
    if palette.deed_draft().is_some() {
        pane = pane.push(deed_bar(palette, tea));
    }
    if let Some(kind) = palette.confirm() {
        pane = pane.push(widget::banner(
            format!("confirm {}? y/n", kind.state()),
            None,
            Some(ToastKind::Warning),
            tea,
            A11y::new("confirm", Role::Status),
        ));
    }
    if !palette.message().is_empty() {
        pane = pane.push(widget::banner(
            palette.message().to_string(),
            None,
            Some(ToastKind::Info),
            tea,
            A11y::new("status", Role::Status),
        ));
    }

    container(pane.spacing(10).width(Fill).height(Fill))
        .width(Fill)
        .height(Fill)
        .style(move |_| icedtea::style::shell(tea))
        .into()
}

fn header(palette: &Palette, tea: Tokens) -> Element<'_, Message> {
    let (live, live_var) = match palette.serve_status() {
        vissue_tui::attach::ServeStatus::Live => ("live", Variant::Success),
        vissue_tui::attach::ServeStatus::Mismatch => ("mismatch", Variant::Warning),
        vissue_tui::attach::ServeStatus::Offline => ("offline", Variant::Quiet),
    };
    let mut line = row![widget::label(
        "vissue",
        widget::LabelFace::Body,
        tea,
        A11y::new("vissue", Role::Header),
    )];
    if let Some(project) = palette.project() {
        line = line.push(
            text(project)
                .size(tea.body())
                .font(icedtea::typo::UI_BOLD)
                .color(tea.text),
        );
    }
    line.push(widget::badge(
        live,
        None,
        tea,
        live_var,
        widget::BadgeSize::Small,
        A11y::new("serve", Role::Status),
    ))
    .spacing(8)
    .align_y(Alignment::Center)
    .into()
}

fn actions(palette: &Palette, tea: Tokens) -> Element<'_, Message> {
    row![
        chips(palette, tea),
        container(find_control(palette, tea)).width(Fill),
        add_bar(palette, tea),
    ]
    .spacing(8)
    .align_y(Alignment::Center)
    .into()
}

fn find_control(palette: &Palette, tea: Tokens) -> Element<'_, Message> {
    widget::search_input(
        palette.query(),
        Message::QueryChanged,
        Some(Message::QueryCleared),
        None,
        tea,
        A11y::new("Search title, id, tags", Role::TextBox),
        // With an id the toolkit puts the caret here on the first frame.
        (palette.typing_in() == Some(Focus::Search)).then(typing_id),
        &[],
    )
}

/// The id of the field that owns typing. No other field has it, so that the
/// caret is there and the keys of the board stay keys everywhere else.
pub(crate) fn typing_id() -> Id {
    Id::new("typing")
}

/// One line of text to type into, with the caret in it from the first frame.
/// Enter and Escape are the board's: the field reports neither, or the board
/// would answer each of them twice.
fn field<'a>(
    palette: &'a Palette,
    owner: Focus,
    placeholder: &str,
    draft: &str,
    on_input: fn(String) -> Message,
    name: &'static str,
    tea: Tokens,
) -> Element<'a, Message> {
    let id = (palette.typing_in() == Some(owner)).then(typing_id);
    let input = widget::text_input(
        placeholder,
        draft,
        on_input,
        None,
        widget::FieldOpts::NONE,
        tea,
        A11y::new(name, Role::TextBox),
        id.clone(),
    );
    match id {
        Some(_) => icedtea::focus::cycle(input, id),
        None => input,
    }
}

fn chips(palette: &Palette, tea: Tokens) -> Element<'_, Message> {
    let mut row = row![].spacing(6);
    if palette.browsing() {
        row = row.push(filter_chip(
            "Projects",
            palette.project_cards().len(),
            true,
            Message::LeaveProject,
            tea,
        ));
        for (filter, label) in [
            (BoardFilter::Claims, "Claims"),
            (BoardFilter::Agenda, "Agenda"),
        ] {
            row = row.push(filter_chip(
                label,
                palette.count(filter),
                false,
                Message::Filter(filter),
                tea,
            ));
        }
        return row.into();
    }
    row = row.push(filter_chip(
        "Projects",
        0,
        false,
        Message::LeaveProject,
        tea,
    ));
    for (filter, label) in BoardFilter::CHIPS {
        row = row.push(filter_chip(
            label,
            palette.count(filter),
            palette.filter() == filter,
            Message::Filter(filter),
            tea,
        ));
    }
    row.into()
}

fn filter_chip(
    label: &str,
    count: usize,
    active: bool,
    msg: Message,
    tea: Tokens,
) -> Element<'static, Message> {
    let title = if count > 0 {
        format!("{label} {count}")
    } else {
        label.to_string()
    };
    widget::chip(
        title.clone(),
        Some(msg),
        None,
        tea,
        chip_variant(active),
        widget::ChipKind::Filter,
        Icons::NONE,
        A11y::button(title),
    )
}

/// The open pane is filled and the others are outlined. `Variant::Chip` has the
/// fill of `Primary`, so it does not tell them apart.
pub(crate) fn chip_variant(active: bool) -> Variant {
    if active {
        Variant::Primary
    } else {
        Variant::Quiet
    }
}

/// Height of a project's row.
const PROJECT_H: f32 = 56.0;

fn project_browser(palette: &Palette, tea: Tokens) -> Element<'_, Message> {
    let cards = palette.project_cards();
    if cards.is_empty() {
        return icedtea::pattern::status_page(
            "No projects under this prefix.",
            "Point --prefix at a Software tree.",
            None,
            tea,
            A11y::new("no-projects", Role::Status),
        );
    }
    let muted = tea.muted;
    let start = Start {
        rows: "projects".to_string(),
        scroll: palette.project_window().scroll,
        selected: Some((
            palette.selected_project_index() as f32 * PROJECT_H,
            PROJECT_H,
        )),
    };
    let list = widget::list_view(
        palette.project_list(),
        palette.project_selection(),
        |click| Message::PickProject(click.id),
        tea,
        widget::ListOpts {
            window: palette.project_window(),
            row_h: PROJECT_H,
            overscan: 2,
            on_scroll: Message::ProjectScroll,
            empty: "No projects under this prefix.",
            meta_color: move |_| muted,
            scroll_id: None,
            // The card face puts a space between the rows that `row_h` does not
            // count, and the end of the list falls below the board.
            face: icedtea::collection::RowFace::<fn(usize) -> f32>::Flush,
            on_check: |_| Message::Noop,
            // New in this version, and there was no context action before, so
            // the row keeps doing nothing on a right click.
            on_context: |_| Message::Noop,
        },
        A11y::new("projects", Role::List),
    );
    starting_at(list, start)
}

fn task_board<'a>(palette: &'a Palette, tea: Tokens) -> Element<'a, Message> {
    let rows = palette.board_rows();
    let selected = palette.selected_index();
    // The list scrolls to this row when a key moves the selection out of sight.
    let cover = rows
        .iter()
        .position(|row| matches!(row, BoardRow::Task { index, .. } if *index == selected));
    let heights = palette.task_heights();
    let start = Start {
        rows: palette.task_rows().to_string(),
        scroll: palette.task_window().scroll,
        selected: cover.and_then(|row| {
            let top = heights.get(..row)?.iter().sum();
            Some((top, *heights.get(row)?))
        }),
    };
    let list = widget::virtual_column(
        heights,
        palette.task_window(),
        2,
        cover,
        Message::TaskScroll,
        // A click handler is a parameter now. The list had none before, and a
        // row that suddenly answered a click would be a change nobody asked
        // for, so it stays inert.
        |_| Message::Noop,
        None,
        tea,
        move |i| match rows.get(i) {
            Some(BoardRow::Header {
                project,
                count,
                open,
                searching,
            }) => group_header(project, *count, *open, *searching, tea),
            Some(BoardRow::Task { index, item }) => task_row(item, *index == selected, tea),
            None => Space::new().height(0).into(),
        },
        A11y::new("tasks", Role::List),
    );
    let list = container(starting_at(list, start))
        .width(Fill)
        .height(Fill)
        .into();
    if palette.painted_id().is_some() {
        list_detail(palette, list, tea)
    } else {
        list
    }
}

fn add_bar(palette: &Palette, tea: Tokens) -> Element<'_, Message> {
    if palette.focus() == Focus::Add {
        field(
            palette,
            Focus::Add,
            "Add a task in the current project",
            palette.add_draft(),
            Message::AddChanged,
            "add",
            tea,
        )
    } else {
        widget::button(
            "+ Add a task",
            Some(Message::FocusAdd),
            tea,
            Variant::Quiet,
            Icons::NONE,
            widget::ButtonOpts::SHRINK,
            A11y::button("Add a task"),
        )
    }
}

fn group_header(
    project: &str,
    count: usize,
    open: bool,
    searching: bool,
    tea: Tokens,
) -> Element<'static, Message> {
    let name = project.to_string();
    let twisty: Element<'static, Message> = text(tree_twisty_mark(open, tea.direction))
        .size(tea.meta())
        .color(tea.muted)
        .into();
    let title: Element<'static, Message> = text(project.to_string())
        .size(tea.body())
        .font(icedtea::typo::UI)
        .color(tea.text)
        .into();
    let count = badge_mark(
        count.to_string(),
        if searching {
            Variant::Primary
        } else {
            Variant::Chip
        },
        tea,
        "count",
    );
    let mut face = row![];
    for kid in icedtea::i18n::order(tea.direction, [twisty, title, count]) {
        face = face.push(kid);
    }
    mouse_area(
        container(
            face.spacing(8)
                .align_y(Alignment::Center)
                .width(Fill)
                .padding([8, 6]),
        )
        .width(Fill)
        .style(move |_| icedtea::style::card(tea, false)),
    )
    .on_press(Message::ToggleProject(name))
    .into()
}

/// Outline indent: four density gaps (16px at Compact), wider than the twisty.
pub(crate) fn tree_indent_px(depth: u32, tea: Tokens) -> f32 {
    depth as f32 * tea.density.gap() * 4.0
}

fn tree_twisty_width(tea: Tokens) -> f32 {
    tea.density.gap() * 2.0 + 4.0
}

fn tree_twisty_mark(expanded: bool, dir: Direction) -> &'static str {
    if expanded {
        "▾"
    } else {
        match dir {
            Direction::Ltr => "▸",
            Direction::Rtl => "◂",
        }
    }
}

fn tree_row<'a>(node: TreeRow<'a>, selected: bool, tea: Tokens) -> Element<'a, Message> {
    let twisty: Element<'a, Message> = if node.has_children {
        let mark = tree_twisty_mark(node.expanded, tea.direction);
        button(text(mark).size(tea.meta()).color(tea.muted))
            .padding((tea.density.gap() / 2.0).max(4.0))
            .style(icedtea::style::button_style(tea, Variant::Ghost))
            .on_press(Message::TreeToggle(node.tea_id))
            .into()
    } else {
        Space::new().width(tree_twisty_width(tea)).into()
    };
    let title_color = title_ink(node.state, tea);
    let pick = node.tea_id;
    let open = node.issue_id.to_string();
    let indent: Element<'a, Message> = Space::new().width(tree_indent_px(node.depth, tea)).into();
    let state = badge_state(node.state, tea);
    let title: Element<'a, Message> = text(node.title.to_string())
        .size(tea.meta())
        .font(icedtea::typo::UI)
        .color(title_color)
        .wrapping(iced::widget::text::Wrapping::Word)
        .width(Fill)
        .into();
    let hit: Element<'a, Message> = {
        let mut face = row![];
        for kid in icedtea::i18n::order(tea.direction, [state, title]) {
            face = face.push(kid);
        }
        mouse_area(
            face.spacing(6)
                .align_y(Alignment::Center)
                .width(Fill)
                .padding(tea.density.gap() / 2.0),
        )
        .on_press(Message::TreePick(pick))
        .on_double_click(Message::OpenIssue(open))
        .into()
    };
    let mut line = row![];
    for kid in icedtea::i18n::order(tea.direction, [indent, twisty, hit]) {
        line = line.push(kid);
    }
    let line = line.spacing(4).align_y(Alignment::Center).width(Fill);
    container(line)
        .width(Fill)
        .style(move |_| icedtea::style::list_row(tea, selected))
        .into()
}

fn task_row(item: &HudItem, selected: bool, tea: Tokens) -> Element<'_, Message> {
    let done = item.state == "DONE";
    let can_toggle = matches!(item.state.as_str(), "TODO" | "DONE");
    let id = item.id.clone();
    let id_toggle = item.id.clone();
    let marks = issue_marks(
        Some(item.priority.as_str()),
        &item.state,
        !item.blocked_by.is_empty(),
        item.claimed_by.is_some(),
        tea,
    );
    let notes = item.notes();
    let title_color = title_ink(&item.state, tea);
    let indent: Element<'_, Message> = Space::new()
        .width(item.depth as f32 * tea.density.gap() * 4.0)
        .into();
    let box_el = widget::checkbox(
        "",
        widget::CheckState::from(done),
        move |_| Message::ToggleDone(id_toggle.clone()),
        tea,
        A11y::new("done", Role::Checkbox).with_disabled(!can_toggle),
    );
    let title = text(item.title.clone())
        .size(tea.body())
        .font(icedtea::typo::UI)
        .color(title_color)
        .wrapping(iced::widget::text::Wrapping::Word)
        .width(Fill);
    let mut body_col = column![title].spacing(2).width(Fill);
    if !notes.is_empty() {
        body_col = body_col.push(
            text(notes)
                .size(tea.meta())
                .color(tea.muted)
                .wrapping(iced::widget::text::Wrapping::Word)
                .width(Fill),
        );
    }
    let project = project_mark(&item.project, tea);
    let hit: Element<'_, Message> = {
        let mut face = row![];
        for kid in icedtea::i18n::order(tea.direction, [marks, body_col.into(), project]) {
            face = face.push(kid);
        }
        mouse_area(face.spacing(8).align_y(Alignment::Start).width(Fill))
            .on_press(Message::SelectId(id))
            .into()
    };
    let mut line = row![];
    for kid in icedtea::i18n::order(tea.direction, [indent, box_el, hit]) {
        line = line.push(kid);
    }
    let body = line
        .spacing(8)
        .align_y(Alignment::Start)
        .width(Fill)
        .padding([8, 6]);
    container(body)
        .width(Fill)
        .style(move |_| icedtea::style::card(tea, selected))
        .into()
}

/// Height of a line as a share of the size of its text.
pub(crate) const LINE: f32 = 1.3;

/// Height that a text of the list takes in a column this wide. The face is the one
/// that the machine has, so the wrapped text is measured and not guessed.
pub(crate) fn text_height(words: &str, size: f32, width: f32) -> f32 {
    // Measuring takes longer than counting. A text that fits in letters wider
    // than those of any face takes one line.
    let widest: f32 = words
        .chars()
        .map(|c| if c.is_ascii() { 0.8 } else { 1.0 })
        .sum();
    if widest * size <= width {
        return size * LINE;
    }
    Paragraph::with_text(iced::advanced::Text {
        content: words,
        bounds: iced::Size::new(width.max(1.0), f32::INFINITY),
        size: size.into(),
        line_height: text::LineHeight::Relative(LINE),
        font: icedtea::typo::UI,
        align_x: text::Alignment::Default,
        align_y: iced::alignment::Vertical::Top,
        shaping: text::Shaping::default(),
        wrapping: text::Wrapping::Word,
    })
    .min_bounds()
    .height
}

/// Extra "blocked" chip only when the state keyword is not already BLOCKED
/// and the heading is still open.
pub(crate) fn extra_blocked_mark(state: &str, blocked: bool) -> bool {
    blocked && matches!(state, "TODO" | "STARTED")
}

/// The title of a finished ticket steps back, done and cancelled alike.
fn title_ink(state: &str, tea: Tokens) -> iced::Color {
    if finished(state) { tea.muted } else { tea.text }
}

fn issue_marks(
    priority: Option<&str>,
    state: &str,
    blocked: bool,
    claimed: bool,
    tea: Tokens,
) -> Element<'static, Message> {
    let mut marks = row![].spacing(4).align_y(Alignment::Center);
    if let Some(priority) = priority {
        marks = marks.push(badge_priority(priority, tea));
    }
    marks = marks.push(badge_state(state, tea));
    if extra_blocked_mark(state, blocked) {
        marks = marks.push(badge_mark("blocked", Variant::Warning, tea, "blocked"));
    }
    if claimed {
        marks = marks.push(badge_mark("claimed", Variant::Primary, tea, "claimed"));
    }
    marks.into()
}

fn project_mark(project: &str, tea: Tokens) -> Element<'static, Message> {
    badge_mark(project.to_string(), Variant::Chip, tea, "project")
}

fn badge_priority(priority: &str, tea: Tokens) -> Element<'static, Message> {
    badge_mark(
        priority.to_string(),
        match priority {
            "A" => Variant::Danger,
            "B" => Variant::Warning,
            _ => Variant::Quiet,
        },
        tea,
        "priority",
    )
}

fn badge_state(state: &str, tea: Tokens) -> Element<'static, Message> {
    badge_mark(state.to_lowercase(), state_variant(state), tea, "state")
}

/// Only a state that somebody has to look at has a fill: work under way, a
/// stop, and a finished ticket.
pub(crate) fn state_variant(state: &str) -> Variant {
    match state {
        "STARTED" => Variant::Primary,
        "BLOCKED" => Variant::Warning,
        "DONE" => Variant::Success,
        _ => Variant::Quiet,
    }
}

fn badge_mark(
    title: impl Into<String>,
    variant: Variant,
    tea: Tokens,
    name: &str,
) -> Element<'static, Message> {
    let title = title.into();
    widget::badge(
        title,
        None,
        tea,
        variant,
        widget::BadgeSize::Small,
        A11y::new(name, Role::Status),
    )
}

fn detail_panel(palette: &Palette, tea: Tokens) -> Element<'_, Message> {
    let main = column![issue_header(palette, tea), issue_main(palette, tea)]
        .spacing(8)
        .width(Fill)
        .height(Fill);
    let body = row![
        container(main).width(Length::FillPortion(3)).height(Fill),
        container(Space::new().width(1).height(Fill)).style(move |_| icedtea::style::hairline(tea)),
        container(side_pane(palette, tea))
            .width(Length::FillPortion(2))
            .height(Fill),
    ]
    .spacing(12)
    .width(Fill)
    .height(Fill);
    container(body.padding(12))
        .width(Fill)
        .height(Fill)
        .style(move |_| icedtea::style::panel(tea))
        .into()
}

fn issue_header(palette: &Palette, tea: Tokens) -> Element<'_, Message> {
    let Some(issue) = palette.header_issue() else {
        return Space::new().width(Fill).into();
    };
    let title_color = title_ink(issue.state, tea);
    column![
        row![
            issue_marks(
                Some(issue.priority),
                issue.state,
                issue.blocked,
                issue.claimed,
                tea,
            ),
            project_mark(issue.project, tea),
        ]
        .spacing(8)
        .align_y(Alignment::Center),
        text(issue.title.to_string())
            .size(tea.body())
            .font(icedtea::typo::UI)
            .color(title_color)
            .wrapping(iced::widget::text::Wrapping::Word)
            .width(Fill),
    ]
    .spacing(6)
    .width(Fill)
    .into()
}

fn side_pane<'a>(palette: &'a Palette, tea: Tokens) -> Element<'a, Message> {
    let titles: Vec<String> = DetailTab::ALL
        .iter()
        .map(|t| t.label().to_string())
        .collect();
    let active = DetailTab::ALL
        .iter()
        .position(|t| *t == palette.detail_tab())
        .unwrap_or(0);
    iced::widget::responsive(move |size| {
        let mut tabs = Tabs::new(titles.clone());
        tabs.select(active);
        tabs.closable = false;
        let bar = widget::tab_bar(
            &tabs,
            |i| Message::DetailTab(DetailTab::ALL[i.min(DetailTab::ALL.len() - 1)]),
            |_| Message::Noop,
            tab_strip_width(size.width),
            false,
            tea,
            A11y::new("detail", Role::Tab),
        );
        let content = pane_scroll(
            detail_tab_body(palette, tea),
            tea,
            A11y::new("detail-scroll", Role::Group),
        );
        column![bar, content].spacing(8).height(Fill).into()
    })
    .width(Fill)
    .height(Fill)
    .into()
}

/// Width that shows the title of every detail tab.
const TAB_TITLES_W: f32 = 250.0;

/// The width to give the tab bar for a pane this wide. The bar reserves about
/// twice what a title takes and puts the tabs beyond that into a list without a
/// label, which hid `recall` on the overlay. Zero asks it for every title.
fn tab_strip_width(pane: f32) -> f32 {
    if pane >= TAB_TITLES_W { 0.0 } else { pane }
}

fn list_detail<'a>(
    palette: &'a Palette,
    list: Element<'a, Message>,
    tea: Tokens,
) -> Element<'a, Message> {
    if palette.preview_hidden() {
        return list;
    }
    icedtea::layout::split_view(
        container(list).width(Fill).into(),
        container(detail_panel(palette, tea)).width(Fill).into(),
        palette.detail_split(),
        palette.split_total(),
        Message::Sash,
        tea.direction,
        tea,
    )
}

fn note_bar(palette: &Palette, tea: Tokens) -> Element<'_, Message> {
    field(
        palette,
        Focus::Note,
        "Add a note to the logbook",
        palette.note_draft().unwrap_or(""),
        Message::NoteChanged,
        "note",
        tea,
    )
}

fn deed_bar(palette: &Palette, tea: Tokens) -> Element<'_, Message> {
    field(
        palette,
        Focus::Deed,
        "Cite a deed: deed-<kind>-<slug>, or sha256:...",
        palette.deed_draft().unwrap_or(""),
        Message::DeedChanged,
        "deed",
        tea,
    )
}

/// Height of a command's row, with the space to the next one.
const COMMAND_H: f32 = 28.0;
/// Width of the column with the keys, enough for `leader+x`.
const CHORD_W: f32 = 72.0;
/// The height of every command's row, for the list to add up.
static COMMAND_HEIGHTS: LazyLock<Vec<f32>> =
    LazyLock::new(|| vec![COMMAND_H; KeyMap::catalog().len()]);

fn command_row<'a>(hit: &CommandHit, selected: bool, tea: Tokens) -> Element<'a, Message> {
    let word = |label: &str| {
        text(label.to_string())
            .size(tea.body())
            .font(icedtea::typo::UI)
            .wrapping(iced::widget::text::Wrapping::None)
    };
    let keys: Element<'a, Message> = word(&hit.chord).width(CHORD_W).into();
    let title: Element<'a, Message> = word(&hit.title).width(Fill).into();
    let mut line = row![].spacing(8);
    for kid in icedtea::i18n::order(tea.direction, [keys, title]) {
        line = line.push(kid);
    }
    mouse_area(
        container(line)
            .width(Fill)
            .padding([4, 8])
            .style(move |_| icedtea::style::list_row(tea, selected)),
    )
    .on_press(Message::CommandRun(hit.id))
    .into()
}

fn command_list(palette: &Palette, tea: Tokens) -> Element<'_, Message> {
    let hits = palette.command_hits();
    if hits.is_empty() {
        return meta("Nothing matches.", tea, A11y::new("empty", Role::Status));
    }
    let selected = palette.command_selected();
    let start = Start {
        rows: palette.command_query().to_string(),
        scroll: 0.0,
        selected: Some((selected as f32 * COMMAND_H, COMMAND_H)),
    };
    let list = widget::virtual_column(
        &COMMAND_HEIGHTS[..hits.len().min(COMMAND_HEIGHTS.len())],
        icedtea::collection::VisibleWindow::new(480.0),
        2,
        Some(selected),
        |_| Message::Noop,
        |_| Message::Noop,
        None,
        tea,
        move |i| match hits.get(i) {
            Some(hit) => command_row(hit, i == selected, tea),
            None => Space::new().height(0).into(),
        },
        A11y::new("command-list", Role::List),
    );
    starting_at(list, start)
}

fn command_overlay(palette: &Palette, tea: Tokens) -> Element<'_, Message> {
    let q = palette.command_query();
    let prompt = if q.is_empty() {
        "type to filter actions".to_string()
    } else {
        format!(": {q}")
    };
    container(
        column![
            widget::label(
                "commands",
                widget::LabelFace::Body,
                tea,
                A11y::new("commands", Role::Header),
            ),
            meta(prompt, tea, A11y::new("query", Role::Status)),
            container(command_list(palette, tea))
                .width(Fill)
                .height(Fill),
            meta(
                "enter runs the same handler as the chord",
                tea,
                A11y::new("hint", Role::Status),
            ),
        ]
        .spacing(12)
        .padding(24),
    )
    .width(Fill)
    .height(Fill)
    .style(move |_| icedtea::style::shell(tea))
    .into()
}

fn help_overlay(palette: &Palette, tea: Tokens) -> Element<'_, Message> {
    let doc = palette.help_md();
    container(
        column![
            widget::label(
                "vissue",
                widget::LabelFace::Body,
                tea,
                A11y::new("help", Role::Header),
            ),
            widget::scroll(
                widget::markdown_view(
                    &doc.items,
                    None,
                    |_| Message::Noop,
                    tea,
                    |url| Message::MdLink(url.to_string()),
                    A11y::new("help-md", Role::Group),
                    widget::MarkdownOpts::default(),
                ),
                tea,
                A11y::new("help-scroll", Role::Group),
                false,
                None,
                None::<fn(f32) -> Message>,
            ),
            meta("esc closes help", tea, A11y::new("hint", Role::Status)),
        ]
        .spacing(12)
        .padding(24),
    )
    .width(Fill)
    .height(Fill)
    .style(move |_| icedtea::style::shell(tea))
    .into()
}

fn detail_tab_body<'a>(palette: &'a Palette, tea: Tokens) -> Element<'a, Message> {
    match palette.detail_tab() {
        DetailTab::Tree => tree_list(palette, tea),
        DetailTab::Related => related_list(palette, tea),
        DetailTab::Notes => notes_body(palette, tea),
        DetailTab::Recall => recall_list(palette, tea),
    }
}

fn select_field<'a>(
    palette: &'a Palette,
    id: &str,
    face: FontFace,
    tea: Tokens,
) -> Option<Element<'a, Message>> {
    let content = palette.selectable(id)?;
    let field = id.to_string();
    Some(widget::selectable(
        content,
        {
            let field = field.clone();
            move |action| Message::SelectField(field.clone(), action)
        },
        tea,
        face,
        A11y::new(field, Role::TextBox),
    ))
}

fn tree_fold_all(all_open: bool, tea: Tokens) -> Element<'static, Message> {
    let (label, msg) = if all_open {
        ("Collapse all", Message::TreeCollapseAll)
    } else {
        ("Expand all", Message::TreeExpandAll)
    };
    button(text(label).size(tea.meta()).color(tea.muted))
        .padding([2, 6])
        .style(icedtea::style::button_style(tea, Variant::Ghost))
        .on_press(msg)
        .into()
}

fn tree_list<'a>(palette: &'a Palette, tea: Tokens) -> Element<'a, Message> {
    let rows = palette.tree_rows();
    // The first row is the ticket itself, which the pane shows already.
    if !rows.iter().any(|row| row.has_children) {
        return meta(
            tab_empty_copy(DetailTab::Tree),
            tea,
            A11y::new("detail-body", Role::Group),
        );
    }
    let selected = palette.tree_selected();
    let mut col = column![tree_fold_all(palette.tree_all_expanded(), tea)].spacing(4);
    for row in rows {
        col = col.push(tree_row(row, selected == Some(row.tea_id), tea));
    }
    col.into()
}

fn notes_body<'a>(palette: &'a Palette, tea: Tokens) -> Element<'a, Message> {
    let Some(detail) = palette.detail() else {
        return meta(
            tab_empty_copy(DetailTab::Notes),
            tea,
            A11y::new("notes", Role::Group),
        );
    };
    if detail.logbook.is_empty() {
        return meta(
            tab_empty_copy(DetailTab::Notes),
            tea,
            A11y::new("notes", Role::Group),
        );
    }
    let mut col = column![].spacing(6);
    for (i, entry) in detail.logbook.iter().enumerate() {
        let mut card = column![].spacing(4).width(Fill);
        if !entry.timestamp.is_empty() {
            card = card.push(meta(
                crate::dates::format_org_stamps(&entry.timestamp),
                tea,
                A11y::new("when", Role::Status),
            ));
        }
        if let (Some(to), from) = (&entry.to_state, &entry.from_state) {
            let mut flip = row![].spacing(6).align_y(Alignment::Center);
            if let Some(from) = from {
                flip = flip.push(badge_state(from, tea));
            }
            flip = flip.push(
                text(state_arrow(tea.direction))
                    .size(tea.meta())
                    .color(tea.muted),
            );
            flip = flip.push(badge_state(to, tea));
            card = card.push(flip);
        }
        if let Some(note) = select_field(palette, &format!("note-{i}"), FontFace::Ui, tea) {
            card = card.push(note);
        }
        if let Some(clock) = select_field(palette, &format!("clock-{i}"), FontFace::Mono, tea) {
            card = card.push(clock);
        }
        col = col.push(
            container(card.padding([6, 4]))
                .width(Fill)
                .style(move |_| icedtea::style::card(tea, false)),
        );
    }
    col.into()
}

fn issue_main<'a>(palette: &'a Palette, tea: Tokens) -> Element<'a, Message> {
    widget::scroll(
        column![issue_fields(palette, tea), issue_prose(palette, tea)]
            .spacing(12)
            .width(Fill)
            .into(),
        tea,
        A11y::new("issue", Role::Group),
        false,
        Some(Id::from(Palette::PREVIEW_SCROLL_ID)),
        Some(Message::PreviewScrolled),
    )
}

fn issue_fields<'a>(palette: &'a Palette, tea: Tokens) -> Element<'a, Message> {
    if palette.excerpt().is_none_or(|excerpt| excerpt.suppressed) || palette.detail().is_none() {
        return column![].into();
    }
    let label_w = palette.excerpt_label_width();
    let mut table = column![].spacing(6).width(Fill);
    for (id, label) in palette.excerpt_form() {
        let Some(content) = palette.selectable(&id) else {
            continue;
        };
        let bind = id.clone();
        table = table.push(widget::value_field(
            label,
            content,
            move |action| Message::SelectField(bind.clone(), action),
            None,
            FontFace::Ui,
            label_w,
            tea,
            tea.direction,
            A11y::new(id, Role::Group),
        ));
    }
    table.into()
}

fn issue_prose<'a>(palette: &'a Palette, tea: Tokens) -> Element<'a, Message> {
    let Some(excerpt) = palette.excerpt() else {
        return meta(
            if palette.detail_body().is_empty() {
                "Select a row."
            } else {
                palette.detail_body()
            },
            tea,
            A11y::new("excerpt", Role::Group),
        );
    };
    if excerpt.suppressed {
        return meta(
            excerpt.text.as_str(),
            tea,
            A11y::new("excerpt", Role::Group),
        );
    }
    let Some(detail) = palette.detail() else {
        return meta(
            if palette.detail_body().is_empty() {
                "Select a row."
            } else {
                palette.detail_body()
            },
            tea,
            A11y::new("excerpt", Role::Group),
        );
    };
    if detail.body.trim().is_empty() {
        return meta("No body.", tea, A11y::new("body", Role::Status));
    }
    select_field(palette, "excerpt-body", FontFace::Ui, tea)
        .unwrap_or_else(|| meta("No body.", tea, A11y::new("body", Role::Status)))
}

fn related_list<'a>(palette: &'a Palette, tea: Tokens) -> Element<'a, Message> {
    let hits = palette.related_hits();
    if hits.is_empty() {
        return meta(
            tab_empty_copy(DetailTab::Related),
            tea,
            A11y::new("related", Role::Group),
        );
    }
    let mut col = column![].spacing(4);
    let selected = palette.painted_id();
    for hit in hits {
        let (priority, blocked, claimed) = palette
            .related_marks(&hit.id)
            .map(|(p, b, c)| (Some(p), b, c))
            .unwrap_or((None, false, false));
        let why = related_why(&hit.evidence);
        let id = hit.id.clone();
        let title_color = title_ink(&hit.state, tea);
        let marks = row![
            issue_marks(priority, &hit.state, blocked, claimed, tea),
            project_mark(&hit.project, tea),
        ]
        .spacing(8)
        .align_y(Alignment::Center)
        .width(Fill);
        let mut body = column![
            marks,
            text(hit.title.clone())
                .size(tea.body())
                .font(icedtea::typo::UI)
                .color(title_color)
                .wrapping(iced::widget::text::Wrapping::Word)
                .width(Fill),
        ]
        .spacing(4)
        .width(Fill)
        .align_x(Alignment::Start);
        if !why.is_empty() {
            body = body.push(meta(why, tea, A11y::new("why", Role::Status)));
        }
        let selected = selected == Some(hit.id.as_str());
        col = col.push(
            mouse_area(
                container(body.padding([8, 6]))
                    .width(Fill)
                    .style(move |_| icedtea::style::card(tea, selected)),
            )
            .on_press(Message::OpenIssue(id)),
        );
    }
    col.into()
}

/// The working set: the plan above the issue, then one card per declared
/// input with the deeds it produced.
fn recall_list<'a>(palette: &'a Palette, tea: Tokens) -> Element<'a, Message> {
    let Some(set) = palette.recall() else {
        return meta(
            tab_empty_copy(DetailTab::Recall),
            tea,
            A11y::new("recall", Role::Group),
        );
    };
    if set.plan.is_empty() && set.inputs.is_empty() && set.produced.is_empty() {
        return meta(
            tab_empty_copy(DetailTab::Recall),
            tea,
            A11y::new("recall", Role::Group),
        );
    }
    let mut col = column![].spacing(4);
    for step in &set.plan {
        let id = step.id.clone();
        col = col.push(
            mouse_area(
                container(
                    column![
                        meta(
                            format!("plan  {}", step.id),
                            tea,
                            A11y::new("plan", Role::Status)
                        ),
                        text(step.title.clone())
                            .size(tea.body())
                            .font(icedtea::typo::UI)
                            .color(tea.muted)
                            .wrapping(iced::widget::text::Wrapping::Word)
                            .width(Fill),
                    ]
                    .spacing(4)
                    .padding([8, 6]),
                )
                .width(Fill)
                .style(move |_| icedtea::style::card(tea, false)),
            )
            .on_press(Message::OpenIssue(id)),
        );
    }
    for input in &set.inputs {
        let id = input.id.clone();
        let title_color = if input.state == "DONE" {
            tea.muted
        } else {
            tea.text
        };
        let mut body = column![
            meta(
                format!("{}  {}  [{}]", input.state, input.id, input.relation),
                tea,
                A11y::new("input", Role::Status)
            ),
            text(input.title.clone())
                .size(tea.body())
                .font(icedtea::typo::UI)
                .color(title_color)
                .wrapping(iced::widget::text::Wrapping::Word)
                .width(Fill),
        ]
        .spacing(4)
        .width(Fill)
        .align_x(Alignment::Start);
        for deed in &input.deeds {
            body = body.push(meta(deed.clone(), tea, A11y::new("deed", Role::Status)));
        }
        if input.deeds.is_empty() {
            body = body.push(meta(
                "no deeds cited".to_string(),
                tea,
                A11y::new("deed", Role::Status),
            ));
        }
        if let Some(note) = &input.last_note {
            body = body.push(meta(
                format!("note: {}", note.lines().next().unwrap_or_default().trim()),
                tea,
                A11y::new("note", Role::Status),
            ));
        }
        col = col.push(
            mouse_area(
                container(body.padding([8, 6]))
                    .width(Fill)
                    .style(move |_| icedtea::style::card(tea, false)),
            )
            .on_press(Message::OpenIssue(id)),
        );
    }
    for deed in &set.produced {
        col = col.push(meta(
            format!("produced  {deed}"),
            tea,
            A11y::new("produced", Role::Status),
        ));
    }
    col.into()
}

/// What a listed ticket is to the open one, in words. The tracker names an edge
/// from the side of the open ticket: `blocked_by` is one that holds it back.
fn related_why(evidence: &[String]) -> String {
    evidence
        .iter()
        .filter_map(|reason| {
            let (name, value) = reason.split_once(':').unwrap_or((reason, ""));
            Some(match name {
                // One word that both texts have tells a reader nothing.
                "term" => return None,
                "org_distance" if value == "1" => "nearby".to_string(),
                "org_distance" => format!("distance {value}"),
                "blocked_by" => "blocks this one".to_string(),
                "blocks" => "waits for this one".to_string(),
                "discovered_from" => "found from this one".to_string(),
                "source_of" => "led to this one".to_string(),
                "pivoted_to" => "replaces this one".to_string(),
                "successor_of" => "replaced by this one".to_string(),
                "org_link" => "linked".to_string(),
                "deed" => "same deed".to_string(),
                other => other.replace('_', " "),
            })
        })
        .collect::<Vec<_>>()
        .join("  ·  ")
}

fn state_arrow(dir: Direction) -> &'static str {
    match dir {
        Direction::Ltr => "→",
        Direction::Rtl => "←",
    }
}

fn tab_empty_copy(tab: DetailTab) -> &'static str {
    match tab {
        DetailTab::Tree => "No tickets under this one.",
        DetailTab::Related => "No related issues.",
        DetailTab::Notes => "No logbook yet. n writes a note.",
        DetailTab::Recall => "Nothing declared: this stands on nothing.",
    }
}

fn pane_scroll<'a>(child: Element<'a, Message>, tea: Tokens, a11y: A11y) -> Element<'a, Message> {
    widget::scroll(child, tea, a11y, false, None, None::<fn(f32) -> Message>)
}

/// icedtea 0.17 folded `widget::meta` into [`widget::label`] + [`widget::LabelFace::Meta`].
fn meta<'a>(s: impl Into<String>, tea: Tokens, a11y: A11y) -> Element<'a, Message> {
    widget::label(s, widget::LabelFace::Meta, tea, a11y)
}

/// Keys that do something on a pane without rows. In a field the letters are text.
fn empty_hint(palette: &Palette) -> &'static str {
    match palette.typing_in() {
        Some(Focus::Add) => "enter adds the ticket, esc closes the field",
        Some(Focus::Search) if palette.query().is_empty() => "esc leaves the field",
        Some(Focus::Search) => "esc empties the field",
        _ => "a to add, / to search",
    }
}

fn empty_copy(palette: &Palette) -> &'static str {
    if palette.filter() == BoardFilter::Search && palette.query().is_empty() {
        return "Type to search id, title, and tags.";
    }
    if !palette.query().is_empty() {
        return "Nothing matches.";
    }
    match palette.filter() {
        BoardFilter::Ready => "Nothing ready in this project.",
        BoardFilter::List => "No issues in this project.",
        BoardFilter::Claims => "No claims.",
        BoardFilter::Agenda => "Nothing dated in the next two weeks.",
        BoardFilter::Search => "Type to search id, title, and tags.",
    }
}

#[cfg(test)]
mod tests {
    use crate::palette::{DetailTab, Focus};

    /// The body of one function in this file; there is no widget tree to walk
    /// headless.
    fn between<'a>(src: &'a str, from: &str, to: &str) -> &'a str {
        let after = src
            .split(from)
            .nth(1)
            .unwrap_or_else(|| panic!("no {from} in view.rs"));
        after
            .split(to)
            .next()
            .unwrap_or_else(|| panic!("no {to} after {from}"))
    }

    /// The board is painted out of icedtea's widgets, reported as one list.
    #[test]
    fn the_board_paints_through_icedtea_widgets() {
        let src = include_str!("view.rs");
        const WIDGETS: &[&str] = &[
            "widget::chip",
            "widget::themed_text_input",
            "widget::search_input_clear",
            "widget::list_view",
            "widget::virtual_column",
            "widget::themed_checkbox",
            "split_view",
            "widget::themed_scroll",
            "icedtea::style::list_row",
            "widget::tab_bar",
            "widget::selectable",
            "widget::value_field",
        ];
        let missing: Vec<&str> = WIDGETS
            .iter()
            .copied()
            .filter(|widget| !src.contains(widget))
            .collect();
        assert!(
            missing.is_empty(),
            "the view no longer paints with: {missing:?}"
        );
        assert!(
            src.contains("icedtea::widget::markdown_view") || src.contains("widget::markdown_view"),
            "notes are not painted through the markdown view"
        );

        const FUNCTIONS: &[&str] = &[
            "fn tree_row",
            "fn tree_fold_all",
            "fn extra_blocked_mark",
            "fn notes_body",
            "fn state_arrow",
        ];
        let gone: Vec<&str> = FUNCTIONS
            .iter()
            .copied()
            .filter(|name| !src.contains(name))
            .collect();
        assert!(gone.is_empty(), "the view no longer defines: {gone:?}");
    }

    /// No text in a list row clips; asserted as the absence of the clipping call.
    #[test]
    fn a_list_row_wraps_its_text_rather_than_clipping_it() {
        let src = include_str!("view.rs");
        let task = between(src, "fn task_row", "fn extra_blocked_mark");
        assert!(task.contains("Wrapping::Word"), "list titles must wrap");
        assert!(
            !task.contains("Wrapping::None"),
            "a text in a list row is set not to wrap, so it will clip"
        );
    }

    /// A tree row answers three gestures: pick it, open it, and read its state.
    #[test]
    fn a_tree_row_picks_opens_and_shows_its_state() {
        let src = include_str!("view.rs");
        let tree = between(src, "fn tree_row", "fn task_row");
        for expected in [
            "Message::TreePick",
            "on_double_click",
            "Message::OpenIssue",
            "badge_state",
        ] {
            assert!(tree.contains(expected), "a tree row has no {expected}");
        }
    }

    /// A project is marked with a chip, which is a label, and never with the danger
    /// variant, which is a warning about the project rather than a name for it.
    #[test]
    fn a_project_mark_is_a_label_and_not_a_warning() {
        let src = include_str!("view.rs");
        let mark = between(src, "fn project_mark", "fn badge_priority");
        assert!(mark.contains("Variant::Chip"));
        assert!(!mark.contains("Variant::Danger"));
    }

    /// The list cuts a row off at the height it is given.
    #[test]
    fn a_row_of_the_list_has_room_for_its_text() {
        use crate::palette::{BoardRow, HudItem, ItemSource};

        let tea = crate::theme::tokens();
        let renderer = crate::screen::renderer();
        let text = "Warn the keeper an hour before the spare lamp runs out, name the \
                    shelf that holds the next one and leave the warning on the panel \
                    until somebody has changed the lamp and written it down";
        let words: Vec<&str> = text.split_whitespace().collect();
        for board in [420.0, 640.0, 960.0, 1400.0] {
            for count in [2, 8, 14, 20, words.len()] {
                for extra in ["", "in two days", text] {
                    for (state, holder) in [("TODO", None), ("STARTED", Some("juno"))] {
                        let item = HudItem {
                            id: "atlas-1".into(),
                            title: words[..count].join(" "),
                            project: "atlas".into(),
                            state: state.into(),
                            priority: "B".into(),
                            source: ItemSource::List,
                            claimed_by: holder.map(str::to_string),
                            due: None,
                            blocked_by: vec!["atlas-2".into()],
                            extra: extra.into(),
                            parent: None,
                            depth: count % 3,
                            group: None,
                        };
                        let slot = BoardRow::Task {
                            index: 0,
                            item: &item,
                        }
                        .height(board);
                        // The board's edges and the scroll rail take the rest.
                        let card = crate::screen::natural_height(
                            crate::view::task_row(&item, false, tea),
                            board - 48.0,
                            &renderer,
                        );
                        let row = format!("{count} words, {extra:?}, {state} on {board}");
                        assert!(slot >= card, "{row}: {card} is cut off at {slot}");
                        if count == 2 && board >= 960.0 && extra != text {
                            assert!(slot - card < 6.0, "{row}: {card} in a slot of {slot}");
                        }
                    }
                }
            }
        }
    }

    /// The title has 90 letters and takes one line, in a wide face too.
    #[test]
    fn a_long_title_on_one_line_has_no_empty_line_under_it() {
        let title = "Warn the keeper an hour before the spare lamp runs out and \
                     name the shelf of the next lamp";
        let mut screen = crate::screen::Screen::over(&[title, "Parse it"]);
        screen.app.palette.enter_project("atlas");
        let heights = screen.app.palette.task_heights();
        assert_eq!(heights[0], heights[1]);
        let mut texts = screen.texts();
        texts.retain(|(text, _)| text == title);
        assert!(texts[0].1.height < 20.0, "it takes two lines: {texts:?}");
    }

    #[test]
    fn a_narrower_board_gives_a_long_title_more_room() {
        let title = "Warn the keeper an hour before the spare lamp runs out of hours";
        let mut screen = crate::screen::Screen::over(&[title]);
        screen.app.palette.enter_project("atlas");
        let wide = screen.app.palette.task_heights().to_vec();
        let narrow = iced::Size::new(400.0, 760.0);
        let _ = screen
            .app
            .update(crate::app::Message::WindowResized(narrow));
        assert!(screen.app.palette.task_heights()[0] > wide[0]);
    }

    /// An open project with 30 tickets.
    fn long_list() -> crate::screen::Screen {
        let titles: Vec<String> = (1..=30).map(|n| format!("Parse header {n}")).collect();
        let titles: Vec<&str> = titles.iter().map(String::as_str).collect();
        let mut screen = crate::screen::Screen::over(&titles);
        screen.app.palette.enter_project("atlas");
        screen
    }

    /// The list has the selected ticket in sight, with the whole of its title.
    fn assert_shows_the_selected(screen: &mut crate::screen::Screen, when: &str) {
        let selected = screen.app.palette.selected_item().expect("a ticket");
        let title = selected.title.clone();
        // The detail pane shows the title too, below its row of tabs.
        let texts = screen.texts();
        let tabs = texts.iter().find(|(text, _)| text == "tree");
        let list_end = tabs.map_or(f32::INFINITY, |(_, tabs)| tabs.y);
        let row = texts
            .iter()
            .find(|(text, seen)| *text == title && seen.y < list_end);
        let (_, seen) = row.unwrap_or_else(|| panic!("after {when} no row shows {title}"));
        assert!(seen.height > 18.0, "after {when} the list cuts {title} off");
    }

    #[test]
    fn the_list_scrolls_to_the_ticket_a_key_selects() {
        let mut screen = long_list();
        for key in ["j", "k"] {
            for _ in 1..30 {
                screen.key(key);
            }
            assert_shows_the_selected(&mut screen, key);
        }
    }

    #[test]
    fn a_list_that_comes_back_shows_its_selected_ticket() {
        let mut screen = long_list();
        for _ in 1..30 {
            screen.key("j");
        }
        screen.key("z");
        assert_shows_the_selected(&mut screen, "hiding the preview");
        screen.key("z");
        assert_shows_the_selected(&mut screen, "showing the preview");
        screen.key("?");
        assert_eq!(screen.app.palette.focus(), Focus::Help);
        screen.key("?");
        assert_shows_the_selected(&mut screen, "the help");
        screen.app.palette.hide();
        assert!(screen.texts().is_empty(), "a hidden board draws nothing");
        screen.app.palette.show();
        assert_shows_the_selected(&mut screen, "a summon");
    }

    #[test]
    fn a_pane_starts_at_its_first_row_wherever_the_last_one_stood() {
        let mut screen = long_list();
        let first = |screen: &mut crate::screen::Screen| {
            let texts = screen.texts();
            let mut rows = texts.iter().filter(|(text, _)| text.starts_with("Parse"));
            rows.next().expect("a row").0.clone()
        };
        let top = first(&mut screen);
        screen.wheel(20.0);
        assert_ne!(first(&mut screen), top, "the wheel does not turn the list");
        screen.key("2");
        assert_eq!(first(&mut screen), top);
    }

    /// On the last of 30 projects, too many for the board.
    fn long_browser() -> crate::screen::Screen {
        let names: Vec<String> = (10..40).map(|n| format!("project-{n}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut screen = crate::screen::Screen::over_projects(&names);
        for _ in 1..names.len() {
            screen.key("j");
        }
        screen
    }

    /// The last project has its whole row on the board.
    fn assert_shows_the_last_project(screen: &mut crate::screen::Screen) {
        let texts = screen.texts();
        let name = texts.iter().position(|(text, _)| text == "project-39");
        let name = name.unwrap_or_else(|| panic!("the last project is not in {texts:?}"));
        let (count, seen) = &texts[name + 1];
        assert_eq!(count, "1 ready");
        assert!(seen.height > 15.0, "the board cuts it off: {seen:?}");
    }

    #[test]
    fn the_last_project_fits_on_the_board() {
        assert_shows_the_last_project(&mut long_browser());
    }

    #[test]
    fn the_board_comes_back_to_the_project_it_left() {
        let mut screen = long_browser();
        screen.named(iced::keyboard::key::Named::Enter);
        assert_eq!(screen.app.palette.project(), Some("project-39"));
        screen.named(iced::keyboard::key::Named::Escape);
        assert!(screen.app.palette.browsing());
        assert_shows_the_last_project(&mut screen);
    }

    #[test]
    fn the_commands_stand_in_a_column_and_the_list_follows_its_cursor() {
        let mut screen = crate::screen::Screen::new();
        screen.key(":");
        let titles: Vec<String> = screen
            .app
            .palette
            .command_hits()
            .into_iter()
            .map(|hit| hit.title)
            .collect();
        let seen = |screen: &mut crate::screen::Screen| -> Vec<(String, iced::Rectangle)> {
            let mut texts = screen.texts();
            texts.retain(|(text, _)| titles.contains(text));
            texts
        };
        let first = seen(&mut screen);
        assert!(
            first.iter().all(|(_, place)| place.x == first[0].1.x),
            "the titles do not start in one line: {first:?}"
        );
        let last = titles.last().expect("a command");
        assert!(!first.iter().any(|(title, _)| title == last), "all fit");
        // Up from the first command goes round to the last one.
        screen.named(iced::keyboard::key::Named::ArrowUp);
        let end = seen(&mut screen);
        assert!(
            end.iter().any(|(title, _)| title == last),
            "the cursor is on {last}, which is not in {end:?}"
        );
    }

    #[test]
    fn a_pane_without_rows_names_keys_that_work() {
        let hints = |keys: [(&str, &str); 2]| {
            let mut screen = crate::screen::Screen::new();
            for (key, hint) in keys {
                screen.key(key);
                let texts = screen.texts();
                assert!(
                    texts.iter().any(|(text, _)| text == hint),
                    "after {key} no {hint:?} in {texts:?}"
                );
            }
        };
        // Nobody holds a ticket, so Claims has no rows.
        hints([
            ("3", "a to add, / to search"),
            ("a", "enter adds the ticket, esc closes the field"),
        ]);
        hints([
            ("/", "esc leaves the field"),
            ("#", "esc empties the field"),
        ]);
    }

    #[test]
    fn the_header_names_the_open_project() {
        let header = |mut screen: crate::screen::Screen| -> Vec<String> {
            let texts = screen.texts();
            let line = texts[0].1.center_y();
            texts
                .into_iter()
                .filter(|(_, place)| (place.y..place.y + place.height).contains(&line))
                .map(|(text, _)| text)
                .collect()
        };
        assert_eq!(header(crate::screen::Screen::new()), ["vissue", "offline"]);
        assert_eq!(
            header(crate::screen::Screen::in_the_project()),
            ["vissue", "atlas", "offline"]
        );
    }

    #[test]
    fn the_tree_of_a_ticket_without_children_says_so() {
        let mut screen = crate::screen::Screen::in_the_project();
        assert_eq!(screen.app.palette.detail_tab(), DetailTab::Tree);
        let texts = screen.texts();
        let shows = |label: &str| texts.iter().any(|(text, _)| text == label);
        assert!(shows("No tickets under this one."), "{texts:?}");
        assert!(!shows("Collapse all"), "there is nothing to collapse");
    }

    #[test]
    fn the_overlay_names_every_detail_tab() {
        let mut screen = crate::screen::Screen::in_the_project();
        let texts = screen.texts();
        for tab in DetailTab::ALL {
            assert!(
                texts.iter().any(|(text, _)| text == tab.label()),
                "no {} on the screen: {texts:?}",
                tab.label()
            );
        }
    }

    /// The toolkit gives two variants one face, so the faces are compared and
    /// not the names.
    #[test]
    fn the_open_pane_and_started_work_look_different_from_the_rest() {
        let tea = crate::theme::tokens();
        let fill = |variant| icedtea::widget::chip_face(tea, variant).0;
        assert_ne!(
            fill(crate::view::chip_variant(true)),
            fill(crate::view::chip_variant(false)),
            "nothing shows which pane is open"
        );
        let state = |name| fill(crate::view::state_variant(name));
        assert_ne!(state("STARTED"), state("TODO"));
        assert_ne!(state("STARTED"), state("BLOCKED"));
        assert_ne!(state("TODO"), state("BLOCKED"));
        assert_ne!(state("TODO"), state("DONE"));
    }

    #[test]
    fn a_related_ticket_says_in_words_what_it_is_to_the_open_one() {
        let why = |reasons: &[&str]| {
            let reasons: Vec<String> = reasons.iter().map(|reason| reason.to_string()).collect();
            crate::view::related_why(&reasons)
        };
        // A row has a `blocked` mark of its own, about its own blockers.
        assert_eq!(why(&["blocked_by"]), "blocks this one");
        assert_eq!(why(&["blocks"]), "waits for this one");
        assert_eq!(
            why(&["term:lamp", "org_distance:1", "child", "same_project"]),
            "nearby  ·  child  ·  same project"
        );
        for reason in [
            "org_distance:2",
            "parent",
            "discovered_from",
            "source_of",
            "pivoted_to",
            "successor_of",
            "org_link",
            "deed:deed-run-lamp",
            "shared_tags",
        ] {
            let words = why(&[reason]);
            assert!(
                !words.is_empty() && !words.contains(['_', ':']),
                "{reason} shows as {words:?}"
            );
        }
    }

    #[test]
    fn tree_indent_is_wider_than_the_twisty() {
        let tea = crate::theme::tokens();
        let step = crate::view::tree_indent_px(1, tea);
        let twisty = tea.density.gap() * 2.0 + 4.0;
        assert!(
            step > twisty,
            "one hop {step} must read deeper than twisty {twisty}"
        );
        assert_eq!(crate::view::tree_indent_px(3, tea), step * 3.0);
    }

    #[test]
    fn extra_blocked_mark_does_not_repeat_state() {
        assert!(!crate::view::extra_blocked_mark("BLOCKED", true));
        assert!(!crate::view::extra_blocked_mark("CANCELLED", true));
        assert!(!crate::view::extra_blocked_mark("DONE", true));
        assert!(crate::view::extra_blocked_mark("TODO", true));
        assert!(crate::view::extra_blocked_mark("STARTED", true));
        assert!(!crate::view::extra_blocked_mark("TODO", false));
    }

    /// The narrow overlay fits three tab labels (48px of chrome per tab in
    /// 360px), the wide pane fits every one, and the keyboard reaches every tab.
    #[test]
    fn every_side_tab_is_reachable_even_where_the_strip_clips() {
        let titles: Vec<String> = DetailTab::ALL
            .iter()
            .map(|t| t.label().to_string())
            .collect();
        assert_eq!(icedtea::widget::tab_visible_count(&titles, 360.0), 3);
        assert_eq!(
            icedtea::widget::tab_visible_count(&titles, 960.0),
            DetailTab::ALL.len(),
            "the wide pane has room for all of them and must show all of them"
        );

        let mut seen = vec![DetailTab::ALL[0]];
        let mut at = DetailTab::ALL[0];
        for _ in 1..DetailTab::ALL.len() {
            at = at.next();
            assert!(!seen.contains(&at), "the cycle repeats before it finishes");
            seen.push(at);
        }
        assert_eq!(
            at.next(),
            DetailTab::ALL[0],
            "the cycle has to close, or the last tab is a dead end"
        );
        for tab in DetailTab::ALL {
            assert!(seen.contains(&tab), "{tab:?} is not reachable by cycling");
        }
    }
}
