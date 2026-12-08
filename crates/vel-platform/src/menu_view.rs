//! Where a self-drawn menu popup goes, which row a point lands on, and what a
//! key does to it. Every coordinate is a physical pixel and nothing here knows
//! about Win32, so the placement and navigation rules are tested on every
//! platform. The window that draws the rows and the native keys that drive them
//! arrive later; this module is only the arithmetic they share.
#![cfg_attr(not(windows), allow(dead_code))]

use crate::menu_skin;

/// Space between a panel's edge and its first or last row. The row highlight
/// insets itself by the same amount, so a selected row sits evenly in the panel.
const PADDING_LOGICAL: i32 = 2;

/// How far a submenu slides back over the panel that opened it, so the two
/// panels' borders meet without a seam between them.
const CASCADE_OVERLAP_LOGICAL: i32 = 4;

/// A rectangle in physical pixels with an exclusive right and bottom edge, the
/// convention Win32 rectangles use.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Rect {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) right: i32,
    pub(crate) bottom: i32,
}

impl Rect {
    pub(crate) fn width(self) -> i32 {
        self.right - self.left
    }

    pub(crate) fn height(self) -> i32 {
        self.bottom - self.top
    }

    pub(crate) fn contains(self, point: Point) -> bool {
        point.x >= self.left && point.x < self.right && point.y >= self.top && point.y < self.bottom
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Point {
    pub(crate) x: i32,
    pub(crate) y: i32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Size {
    pub(crate) width: i32,
    pub(crate) height: i32,
}

/// The physical pixels the popup's shadow needs on each side of its panel. The
/// style owns the number, because it is also what the shadow is painted from.
pub(crate) fn shadow_outset(dpi: u32) -> i32 {
    menu_skin::popup_outset(dpi)
}

/// What a row does when it is chosen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A command, with or without a shortcut written beside it.
    Item,
    /// The rule that groups the rows around it.
    Separator,
    /// A row that opens another panel instead of running anything.
    Submenu,
}

/// One row of a popup, as the view needs it: what to draw and how to navigate,
/// but never the command payload behind the row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Row {
    /// Caption without prefix markers or a shortcut; the mnemonic is separate.
    pub(crate) text: String,
    /// Display form of the chord (`Ctrl+Shift+C`), empty when there is none.
    pub(crate) shortcut: String,
    /// Access key that picks this row from the keyboard.
    pub(crate) mnemonic: Option<char>,
    pub(crate) kind: Kind,
    pub(crate) enabled: bool,
    pub(crate) checked: bool,
    /// The rows of this row's submenu, empty for everything but a `Submenu`.
    pub(crate) children: Vec<Row>,
}

impl Row {
    /// Whether the keyboard may stop on this row. The system menu walks over
    /// separators and disabled commands, and so does this one.
    fn selectable(&self) -> bool {
        self.kind != Kind::Separator && self.enabled
    }

    fn has_mnemonic(&self, letter: char) -> bool {
        self.mnemonic
            .is_some_and(|mnemonic| mnemonic.eq_ignore_ascii_case(&letter))
    }
}

/// The measurements one popup lays its rows out with, resolved at the display's
/// DPI. Only `width` comes from the font; it is the widest row as the platform
/// measured it with the menu font, so the pure geometry never needs a DC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Metrics {
    /// Height of one command row.
    pub(crate) row: i32,
    /// Height of a separator row, which is shorter than a command.
    pub(crate) separator: i32,
    /// Space above the first and below the last row.
    pub(crate) padding: i32,
    pub(crate) width: i32,
}

impl Metrics {
    /// `text_height` and `width` are measured with the menu font at `dpi`; the
    /// rest is the same scale the owner-drawn bar already uses, so a popup and
    /// the bar it opens from agree at every display scale.
    pub(crate) fn new(text_height: i32, width: i32, dpi: u32) -> Self {
        Self {
            row: menu_skin::popup_item_size((0, text_height), 0, dpi).1,
            separator: menu_skin::separator_height(dpi),
            padding: menu_skin::px(PADDING_LOGICAL, dpi),
            width,
        }
    }

    pub(crate) fn height(self, kind: Kind) -> i32 {
        if kind == Kind::Separator {
            self.separator
        } else {
            self.row
        }
    }
}

/// A laid-out panel: how big it is and which slice of its rows it shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Panel {
    pub(crate) width: i32,
    pub(crate) height: i32,
    /// How many rows fit in the space the anchor left.
    pub(crate) visible_rows: usize,
    /// Index of the first visible row, which scrolling moves.
    pub(crate) offset: usize,
}

impl Panel {
    pub(crate) fn size(self) -> Size {
        Size {
            width: self.width,
            height: self.height,
        }
    }

    /// The panel's rectangle when its top-left corner sits at `origin`.
    pub(crate) fn rect(self, origin: Point) -> Rect {
        Rect {
            left: origin.x,
            top: origin.y,
            right: origin.x + self.width,
            bottom: origin.y + self.height,
        }
    }

    /// Scrolls by `delta` rows, stopping at either end of the list.
    pub(crate) fn scroll(&mut self, delta: i32, rows: usize) {
        let last = rows.saturating_sub(self.visible_rows);
        let offset = i64::from(delta).saturating_add(self.offset as i64);
        self.offset = offset.clamp(0, last as i64) as usize;
    }

    /// Scrolls the least amount that brings `index` into view, so a wrapped or
    /// mnemonic selection never lands on a row the panel is not showing.
    pub(crate) fn reveal(&mut self, index: usize) {
        if index < self.offset {
            self.offset = index;
        } else if self.visible_rows > 0 && index >= self.offset + self.visible_rows {
            self.offset = index + 1 - self.visible_rows;
        }
    }

    /// Recomputes how many rows fit in the height the panel already has, when
    /// the visible slice starts somewhere else. A menu keeps the height it
    /// opened with while it scrolls, so a page that starts on a run of taller
    /// rules than average simply shows fewer rows rather than spilling past the
    /// bottom padding. At offset zero this reproduces [`layout`] exactly.
    pub(crate) fn refit(&mut self, rows: &[Row], metrics: Metrics) {
        let mut height = metrics.padding * 2;
        let mut visible_rows = 0;
        for row in rows.iter().skip(self.offset) {
            let next = height + metrics.height(row.kind);
            if visible_rows > 0 && next > self.height {
                break;
            }
            height = next;
            visible_rows += 1;
        }
        self.visible_rows = visible_rows;
    }
}

/// How a popup of `rows` fits in `available` physical pixels of height, which is
/// whatever the anchor leaves before the work area's edge on the side it opens.
/// A space too short for even one row still shows the first row: a menu scrolls
/// rather than opening empty.
pub(crate) fn layout(rows: &[Row], metrics: Metrics, available: i32) -> Panel {
    let mut height = metrics.padding * 2;
    let mut visible_rows = 0;
    for row in rows {
        let next = height + metrics.height(row.kind);
        if visible_rows > 0 && next > available {
            break;
        }
        height = next;
        visible_rows += 1;
    }
    Panel {
        width: metrics.width,
        height,
        visible_rows,
        offset: 0,
    }
}

/// Which part of the panel a point in screen coordinates lands on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Hit {
    /// No part of the popup is there.
    Outside,
    /// The panel's own padding, which still belongs to the menu and must not
    /// let the click through to the window underneath.
    Panel,
    /// A row, by its index in the model.
    Row(usize),
}

/// The row under `point`, with the panel's top-left corner at `origin`.
pub(crate) fn hit(
    rows: &[Row],
    metrics: Metrics,
    panel: Panel,
    origin: Point,
    point: Point,
) -> Hit {
    let rect = panel.rect(origin);
    if !rect.contains(point) {
        return Hit::Outside;
    }
    let mut top = rect.top + metrics.padding;
    if point.y < top {
        return Hit::Panel;
    }
    let visible = rows
        .iter()
        .enumerate()
        .skip(panel.offset)
        .take(panel.visible_rows);
    for (index, row) in visible {
        let bottom = top + metrics.height(row.kind);
        if point.y < bottom {
            return Hit::Row(index);
        }
        top = bottom;
    }
    Hit::Panel
}

/// The rectangle the row at `index` covers when the panel's top-left corner is
/// at `origin`, in the same coordinates [`hit`] reports. This is what a hover
/// repaints, and `None` when the panel is not showing that row.
pub(crate) fn row_rect(
    rows: &[Row],
    metrics: Metrics,
    panel: Panel,
    origin: Point,
    index: usize,
) -> Option<Rect> {
    if index < panel.offset || index >= panel.offset.saturating_add(panel.visible_rows) {
        return None;
    }
    let mut top = origin.y + metrics.padding;
    for (at, row) in rows.iter().enumerate().skip(panel.offset) {
        let bottom = top + metrics.height(row.kind);
        if at == index {
            // Rows span the panel's whole width; the highlight inside them is
            // the part that is inset, and painting the row clears both.
            return Some(Rect {
                left: origin.x,
                top,
                right: origin.x + panel.width,
                bottom,
            });
        }
        top = bottom;
    }
    None
}

/// One key, already translated from its native virtual key and modifiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Key {
    Up,
    Down,
    Home,
    End,
    /// One page towards the top of a menu that scrolls.
    PageUp,
    /// One page towards the bottom of a menu that scrolls.
    PageDown,
    Left,
    Right,
    Enter,
    Escape,
    /// A printable key, which may pick a row by its mnemonic.
    Character(char),
}

/// Where a popup sits in the chain, which is what Left and Escape do differently.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Level {
    /// The dropdown under a menu bar item.
    Bar,
    /// A panel opened by a submenu row.
    Submenu,
    /// A menu opened at a point, with nothing on either side of it.
    Context,
}

/// The popup's own navigation state, which the session keeps between keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct State {
    /// The highlighted row, by its index in the model.
    pub(crate) hot: Option<usize>,
    /// Whether the highlighted row's submenu is showing.
    pub(crate) open: bool,
    pub(crate) level: Level,
}

impl State {
    pub(crate) fn new(level: Level) -> Self {
        Self {
            hot: None,
            open: false,
            level,
        }
    }
}

/// What a key asked the session to do. The session owns the windows, so the
/// view only names the intent and never closes or moves anything itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Nav {
    /// Nothing changed; the popup keeps the state it has.
    Idle,
    /// Light another row, which also closes any open submenu.
    Move(Option<usize>),
    /// Show the submenu of the row at this index.
    Open(usize),
    /// Hide the open submenu and stay on its parent row.
    CloseSubmenu,
    /// Run the row at this index and close the chain.
    Activate(usize),
    /// Close this popup and hand control back to the one that opened it.
    Close,
    /// Close every popup of the session.
    CloseAll,
    /// Move this many places along the menu bar.
    Walk(i32),
    /// Turn the visible slice of the rows by this many pages. Only the panel
    /// moves; the highlight stays on its row, so the page arrows never change
    /// what Enter would run.
    Turn(i32),
}

/// What `key` means for a popup showing `rows` in `state`.
pub(crate) fn navigate(key: Key, rows: &[Row], state: State) -> Nav {
    match key {
        Key::Up => Nav::Move(walk(rows, state.hot, -1)),
        Key::Down => Nav::Move(walk(rows, state.hot, 1)),
        Key::Home => Nav::Move(edge(rows, false)),
        Key::End => Nav::Move(edge(rows, true)),
        Key::PageUp => Nav::Turn(-1),
        Key::PageDown => Nav::Turn(1),
        Key::Right => match hot_row(rows, state.hot) {
            Some((index, row)) if row.kind == Kind::Submenu => {
                if row.enabled {
                    Nav::Open(index)
                } else {
                    Nav::Idle
                }
            }
            // Past the last row of a bar dropdown the bar is what moves next.
            _ if state.level == Level::Bar => Nav::Walk(1),
            _ => Nav::Idle,
        },
        Key::Left => {
            if state.open {
                Nav::CloseSubmenu
            } else {
                match state.level {
                    Level::Bar => Nav::Walk(-1),
                    Level::Submenu => Nav::Close,
                    // A menu opened at a point has nothing to the left of it,
                    // so the key is simply not its business.
                    Level::Context => Nav::Idle,
                }
            }
        }
        Key::Enter => match hot_row(rows, state.hot) {
            Some((index, row)) if row.enabled && row.kind == Kind::Submenu => Nav::Open(index),
            Some((index, row)) if row.enabled => Nav::Activate(index),
            _ => Nav::Idle,
        },
        Key::Escape => {
            if state.level == Level::Bar {
                Nav::CloseAll
            } else {
                Nav::Close
            }
        }
        Key::Character(letter) => {
            // The first row carrying the mnemonic wins. Menus hand out one
            // letter per menu, so a second row with the same one is the rare
            // translation case, and the earlier row is still the one meant.
            match rows.iter().position(|row| row.has_mnemonic(letter)) {
                Some(index) if rows[index].kind == Kind::Submenu && rows[index].enabled => {
                    Nav::Open(index)
                }
                Some(index) if rows[index].enabled => Nav::Activate(index),
                Some(index) => Nav::Move(Some(index)),
                None => Nav::Idle,
            }
        }
    }
}

fn hot_row(rows: &[Row], hot: Option<usize>) -> Option<(usize, &Row)> {
    let index = hot?;
    Some((index, rows.get(index)?))
}

/// The next selectable row `step` places away, wrapping around either end. With
/// nothing lit yet, a step down starts at the first row and a step up at the
/// last, so the first press always lands on a row.
fn walk(rows: &[Row], hot: Option<usize>, step: i32) -> Option<usize> {
    let count = rows.len();
    if count == 0 {
        return None;
    }
    let anchor = match hot {
        Some(hot) => hot % count,
        None if step > 0 => count - 1,
        None => 0,
    };
    for distance in 1..=count {
        let index =
            (anchor as i64 + i64::from(step) * distance as i64).rem_euclid(count as i64) as usize;
        if rows[index].selectable() {
            return Some(index);
        }
    }
    hot
}

/// The first or last selectable row, which is where Home and End go.
fn edge(rows: &[Row], last: bool) -> Option<usize> {
    if last {
        rows.iter().rposition(Row::selectable)
    } else {
        rows.iter().position(Row::selectable)
    }
}

/// The first row the keyboard may stop on, which is where a submenu opens with
/// its highlight so that Enter acts on it without another key first.
pub(crate) fn first_selectable(rows: &[Row]) -> Option<usize> {
    edge(rows, false)
}

/// Where a panel of `size` goes for `anchor`: below it and left-aligned, flipped
/// above when the work area leaves no room below, and nudged so the panel and,
/// where it can, its shadow stay inside the work area. The result is the panel's
/// screen rectangle; [`window_rect`] turns it into the window that carries the
/// shadow.
pub(crate) fn place(size: Size, anchor: Rect, work: Rect, shadow: i32) -> Rect {
    let below = anchor.bottom;
    let above = anchor.top - size.height;
    let top = if fits(below, size.height, work.top, work.bottom, shadow) {
        below
    } else if fits(above, size.height, work.top, work.bottom, shadow) {
        above
    } else if work.bottom - anchor.bottom >= anchor.top - work.top {
        // Neither side holds the whole panel and its shadow, so it opens on the
        // side with more room and the clamp below cuts it into the work area.
        below
    } else {
        above
    };
    let left = fit(anchor.left, size.width, work.left, work.right, shadow);
    let top = fit(top, size.height, work.top, work.bottom, shadow);
    Rect {
        left,
        top,
        right: left + size.width,
        bottom: top + size.height,
    }
}

/// Where a submenu of `size` goes when it opens from `row` inside `parent`:
/// against the parent's right edge, flipped to the left when the work area has
/// no room right of it, and kept inside the work area on both axes.
pub(crate) fn cascade(
    parent: Rect,
    row: Rect,
    size: Size,
    work: Rect,
    shadow: i32,
    dpi: u32,
) -> Rect {
    let overlap = menu_skin::px(CASCADE_OVERLAP_LOGICAL, dpi);
    let right = parent.right - overlap;
    let left = parent.left - size.width + overlap;
    let x = if fits(right, size.width, work.left, work.right, shadow) {
        right
    } else if fits(left, size.width, work.left, work.right, shadow) {
        left
    } else if work.right - parent.right >= parent.left - work.left {
        right
    } else {
        left
    };
    let left = fit(x, size.width, work.left, work.right, shadow);
    // The submenu opens level with the row that opened it, then slides to keep
    // itself inside the work area when that row is near an edge.
    let top = fit(row.top, size.height, work.top, work.bottom, shadow);
    Rect {
        left,
        top,
        right: left + size.width,
        bottom: top + size.height,
    }
}

/// The window that carries a panel: the panel plus the ring its shadow paints
/// into. Only the panel is what has to stay inside the work area.
pub(crate) fn window_rect(panel: Rect, shadow: i32) -> Rect {
    Rect {
        left: panel.left - shadow,
        top: panel.top - shadow,
        right: panel.right + shadow,
        bottom: panel.bottom + shadow,
    }
}

/// Whether a span of `extent` starting at `position` clears both edges of the
/// work area by `inset`, which is what keeps a shadow from being cut off.
fn fits(position: i32, extent: i32, low: i32, high: i32, inset: i32) -> bool {
    position >= low + inset && position + extent + inset <= high
}

/// Moves a span of `extent` along one axis inside `[low, high)`.
///
/// The first clamp pulls the span clear of both edges by `inset` so its shadow
/// is not cut. The second holds the span itself inside the range: when the
/// range is too short for both, the panel wins over its shadow and its leading
/// edge stays visible, because a menu whose top-left corner is off-screen
/// cannot be clicked at all.
fn fit(position: i32, extent: i32, low: i32, high: i32, inset: i32) -> i32 {
    let shadowed = position.clamp(low + inset, (high - extent - inset).max(low + inset));
    shadowed.clamp(low, (high - extent).max(low))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(text: &str) -> Row {
        Row {
            text: text.into(),
            shortcut: String::new(),
            mnemonic: None,
            kind: Kind::Item,
            enabled: true,
            checked: false,
            children: Vec::new(),
        }
    }

    fn disabled(text: &str) -> Row {
        Row {
            enabled: false,
            ..item(text)
        }
    }

    fn submenu(text: &str) -> Row {
        Row {
            kind: Kind::Submenu,
            children: vec![item("Inner")],
            ..item(text)
        }
    }

    fn separator() -> Row {
        Row {
            kind: Kind::Separator,
            enabled: false,
            ..item("-")
        }
    }

    fn with_mnemonic(text: &str, letter: char) -> Row {
        Row {
            mnemonic: Some(letter),
            ..item(text)
        }
    }

    fn state(hot: Option<usize>) -> State {
        State {
            hot,
            ..State::new(Level::Context)
        }
    }

    fn bar(hot: Option<usize>) -> State {
        State {
            hot,
            ..State::new(Level::Bar)
        }
    }

    /// Four rows where only the first and last may be chosen.
    fn gapped() -> [Row; 4] {
        [item("Open"), separator(), disabled("Rename"), item("Close")]
    }

    #[test]
    fn arrows_step_over_separators_and_disabled_rows_and_wrap() {
        let rows = gapped();
        assert_eq!(navigate(Key::Down, &rows, state(None)), Nav::Move(Some(0)));
        assert_eq!(
            navigate(Key::Down, &rows, state(Some(0))),
            Nav::Move(Some(3))
        );
        // Past the last selectable row the highlight returns to the first.
        assert_eq!(
            navigate(Key::Down, &rows, state(Some(3))),
            Nav::Move(Some(0))
        );
        assert_eq!(navigate(Key::Up, &rows, state(None)), Nav::Move(Some(3)));
        assert_eq!(navigate(Key::Up, &rows, state(Some(3))), Nav::Move(Some(0)));
        assert_eq!(navigate(Key::Up, &rows, state(Some(0))), Nav::Move(Some(3)));
        // A popup with nothing to choose keeps its highlight where it is.
        let empty = [separator(), disabled("Rename")];
        assert_eq!(
            navigate(Key::Down, &empty, state(Some(1))),
            Nav::Move(Some(1))
        );
        assert_eq!(navigate(Key::Down, &empty, state(None)), Nav::Move(None));
    }

    #[test]
    fn home_and_end_jump_to_the_selectable_ends() {
        let rows = gapped();
        assert_eq!(
            navigate(Key::Home, &rows, state(Some(3))),
            Nav::Move(Some(0))
        );
        assert_eq!(
            navigate(Key::End, &rows, state(Some(0))),
            Nav::Move(Some(3))
        );
        // Home and End skip the same rows the arrows do.
        let edges = [separator(), item("Open"), item("Close"), separator()];
        assert_eq!(navigate(Key::Home, &edges, state(None)), Nav::Move(Some(1)));
        assert_eq!(navigate(Key::End, &edges, state(None)), Nav::Move(Some(2)));
    }

    #[test]
    fn right_and_left_open_and_close_submenus_and_walk_the_bar() {
        let rows = [item("Open"), submenu("Recent")];
        // A submenu row opens its own panel; anything else on a bar dropdown
        // sends the bar to the neighbouring menu instead.
        assert_eq!(navigate(Key::Right, &rows, bar(Some(1))), Nav::Open(1));
        assert_eq!(navigate(Key::Right, &rows, bar(Some(0))), Nav::Walk(1));
        assert_eq!(navigate(Key::Left, &rows, bar(Some(0))), Nav::Walk(-1));
        assert_eq!(
            navigate(
                Key::Left,
                &rows,
                State {
                    open: true,
                    ..bar(Some(1))
                }
            ),
            Nav::CloseSubmenu
        );
        // A disabled submenu row is passed over rather than opened.
        let shut = [disabled("Recent")];
        assert_eq!(navigate(Key::Right, &shut, state(Some(0))), Nav::Idle);
        // Outside the bar there is no neighbour to walk to.
        assert_eq!(navigate(Key::Right, &rows, state(Some(0))), Nav::Idle);
        assert_eq!(navigate(Key::Left, &rows, state(Some(0))), Nav::Idle);
    }

    #[test]
    fn escape_closes_one_level_and_the_whole_bar_session_at_the_top() {
        let rows = [item("Save")];
        assert_eq!(
            navigate(Key::Escape, &rows, state(None)),
            Nav::Close,
            "a context menu closes"
        );
        let nested = State::new(Level::Submenu);
        assert_eq!(navigate(Key::Escape, &rows, nested), Nav::Close);
        assert_eq!(
            navigate(Key::Escape, &rows, bar(Some(0))),
            Nav::CloseAll,
            "the bar's own dropdown closes the session"
        );
        // Left closes a submenu panel itself, one level down at a time.
        assert_eq!(
            navigate(Key::Left, &rows, State::new(Level::Submenu)),
            Nav::Close
        );
    }

    #[test]
    fn enter_opens_a_submenu_and_runs_an_enabled_command() {
        let rows = [item("Open"), submenu("Recent"), disabled("Rename")];
        assert_eq!(
            navigate(Key::Enter, &rows, state(Some(0))),
            Nav::Activate(0)
        );
        assert_eq!(navigate(Key::Enter, &rows, state(Some(1))), Nav::Open(1));
        assert_eq!(navigate(Key::Enter, &rows, state(Some(2))), Nav::Idle);
        assert_eq!(navigate(Key::Enter, &rows, state(None)), Nav::Idle);
    }

    #[test]
    fn the_first_row_with_a_mnemonic_wins() {
        let rows = [
            with_mnemonic("Save", 'S'),
            with_mnemonic("Sort", 'S'),
            with_mnemonic("Open", 'O'),
        ];
        assert_eq!(
            navigate(Key::Character('s'), &rows, state(None)),
            Nav::Activate(0)
        );
        // The first match wins even when it cannot run and a later one could.
        let mixed = [disabled("Sort"), item("Save")];
        let mixed = [
            Row {
                mnemonic: Some('S'),
                ..mixed[0].clone()
            },
            Row {
                mnemonic: Some('S'),
                ..mixed[1].clone()
            },
        ];
        assert_eq!(
            navigate(Key::Character('S'), &mixed, state(None)),
            Nav::Move(Some(0))
        );
        // A submenu's mnemonic opens it; an unknown letter does nothing.
        let nested = [Row {
            mnemonic: Some('R'),
            ..submenu("Recent")
        }];
        assert_eq!(
            navigate(Key::Character('r'), &nested, state(None)),
            Nav::Open(0)
        );
        assert_eq!(navigate(Key::Character('z'), &rows, state(None)), Nav::Idle);
    }

    #[test]
    fn layout_shows_the_rows_that_fit_and_scrolls_the_rest() {
        let metrics = Metrics::new(15, 200, 96);
        let rows: Vec<Row> = (0..10).map(|n| item(&format!("Row {n}"))).collect();
        // Eight command rows plus the padding overrun 200 px, so seven fit.
        let panel = layout(&rows, metrics, 200);
        assert_eq!(panel.visible_rows, 7);
        assert_eq!(panel.height, 7 * metrics.row + 2 * metrics.padding);
        assert_eq!(panel.offset, 0);
        assert_eq!(panel.width, 200);
        // A space too short for one row still shows one, clipping it rather
        // than opening an empty panel.
        let tiny = layout(&rows, metrics, 10);
        assert_eq!(tiny.visible_rows, 1);
        assert_eq!(tiny.height, metrics.row + 2 * metrics.padding);
        // Scrolling stops at both ends and reveal() moves as little as it can.
        let mut panel = panel;
        panel.reveal(9);
        assert_eq!(panel.offset, 3);
        panel.reveal(4);
        assert_eq!(panel.offset, 3);
        panel.reveal(0);
        assert_eq!(panel.offset, 0);
        panel.scroll(100, rows.len());
        assert_eq!(panel.offset, 3);
        panel.scroll(-100, rows.len());
        assert_eq!(panel.offset, 0);
    }

    #[test]
    fn a_scrolled_panel_keeps_its_height_and_refits_its_rows() {
        let metrics = Metrics::new(15, 200, 96);
        // Eight command rows fit the space the menu opened in, so the panel is
        // that tall and scrolls the rest.
        let mut rows: Vec<Row> = (0..10).map(|n| item(&format!("Row {n}"))).collect();
        let mut panel = layout(&rows, metrics, 200);
        assert_eq!(panel.visible_rows, 7);
        let height = panel.height;
        // A page starts on rows of the same size, so the page still holds seven
        // and the panel keeps the height it opened with.
        panel.offset = 3;
        panel.refit(&rows, metrics);
        assert_eq!(
            (panel.offset, panel.visible_rows, panel.height),
            (3, 7, height)
        );
        // A page that starts on a run of rules fits fewer rows, because a rule
        // is shorter than a command: eight command rows would overflow the
        // panel, so one of them is left for the next page.
        for row in &mut rows[4..8] {
            *row = separator();
        }
        panel.offset = 4;
        panel.refit(&rows, metrics);
        assert!(panel.visible_rows < 7);
        let shown = metrics.padding * 2
            + rows[4..4 + panel.visible_rows]
                .iter()
                .map(|row| metrics.height(row.kind))
                .sum::<i32>();
        assert!(shown <= panel.height, "the last row stays inside the panel");
        // Refitting at the top of the list is the layout that was decided there.
        let fresh = layout(&rows, metrics, 200);
        let mut top = fresh;
        top.refit(&rows, metrics);
        assert_eq!(top.visible_rows, fresh.visible_rows);
        assert_eq!(top.height, fresh.height);
    }

    #[test]
    fn a_submenu_opens_on_its_first_selectable_row() {
        // The row the keyboard lands on when a submenu opens without the pointer
        // having chosen one, so Enter runs the first thing the menu offers.
        assert_eq!(first_selectable(&gapped()), Some(0));
        let edges = [separator(), disabled("Rename"), item("Open")];
        assert_eq!(first_selectable(&edges), Some(2));
        // A menu with nothing to choose has no row to land on.
        assert_eq!(first_selectable(&[separator(), disabled("Rename")]), None);
        assert_eq!(first_selectable(&[]), None);
    }

    #[test]
    fn the_page_keys_turn_the_visible_slice() {
        let rows = [item("Open"), item("Close")];
        assert_eq!(navigate(Key::PageDown, &rows, state(Some(0))), Nav::Turn(1));
        assert_eq!(navigate(Key::PageUp, &rows, state(Some(0))), Nav::Turn(-1));
        // Paging never moves the highlight, so it does not matter which row is
        // lit, and it does not walk the menu bar either.
        assert_eq!(navigate(Key::PageUp, &rows, bar(Some(1))), Nav::Turn(-1));
    }

    #[test]
    fn hit_reports_the_row_under_a_point() {
        for dpi in [96, 120, 144] {
            let metrics = Metrics::new(15, 200, dpi);
            let rows = [item("Open"), separator(), item("Close")];
            let panel = layout(&rows, metrics, 500);
            let origin = Point { x: 100, y: 50 };
            let at = |x, y| hit(&rows, metrics, panel, origin, Point { x, y });
            let top = origin.y + metrics.padding;
            assert_eq!(at(150, origin.y - 1), Hit::Outside);
            // The padding above the first row and below the last belongs to the
            // panel: a click there must not reach the window underneath.
            assert_eq!(at(150, origin.y), Hit::Panel);
            assert_eq!(at(150, top - 1), Hit::Panel);
            assert_eq!(at(150, top), Hit::Row(0));
            assert_eq!(at(150, top + metrics.row - 1), Hit::Row(0));
            assert_eq!(at(150, top + metrics.row), Hit::Row(1));
            assert_eq!(at(150, top + metrics.row + metrics.separator), Hit::Row(2));
            assert_eq!(at(150, origin.y + panel.height - 1), Hit::Panel);
            assert_eq!(at(150, origin.y + panel.height), Hit::Outside);
            assert_eq!(at(origin.x - 1, top), Hit::Outside);
            assert_eq!(at(origin.x + panel.width, top), Hit::Outside);
            // A scrolled panel hits the rows it is showing, by model index.
            let mut scrolled = panel;
            scrolled.offset = 2;
            scrolled.visible_rows = 1;
            assert_eq!(
                hit(&rows, metrics, scrolled, origin, Point { x: 150, y: top }),
                Hit::Row(2)
            );
        }
    }

    #[test]
    fn placement_flips_above_when_below_would_overflow() {
        let work = Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let size = Size {
            width: 320,
            height: 200,
        };
        // At 96 DPI: under the bar item, left-aligned with it.
        let mut anchor = Rect {
            left: 100,
            top: 0,
            right: 160,
            bottom: 24,
        };
        assert_eq!(
            place(size, anchor, work, 24),
            Rect {
                left: 100,
                top: 24,
                right: 420,
                bottom: 224
            }
        );
        // A menu whose anchor is near the bottom opens upwards instead.
        anchor = Rect {
            left: 100,
            top: 1000,
            right: 160,
            bottom: 1024,
        };
        assert_eq!(place(size, anchor, work, 24).bottom, anchor.top);
        // The same rule at every display scale: the panel always clears the bar
        // when there is room, and always flips rather than running off-screen.
        for dpi in [96, 120, 144] {
            let shadow = shadow_outset(dpi);
            let tall = Rect {
                left: 100,
                top: 0,
                right: 160,
                bottom: menu_skin::px(30, dpi),
            };
            let placed = place(size, tall, work, shadow);
            assert_eq!(placed.top, tall.bottom, "opens under the bar at {dpi} DPI");
            let low = Rect {
                left: 100,
                // Exactly the shadow's room above the work area's edge, so the
                // flip lands the panel and its shadow without a further nudge.
                top: work.bottom - shadow,
                right: 160,
                bottom: work.bottom,
            };
            let placed = place(size, low, work, shadow);
            assert_eq!(placed.bottom, low.top, "flips above at {dpi} DPI");
            assert!(placed.left == low.left, "stays under its anchor at {dpi}");
        }
    }

    #[test]
    fn placement_clamps_horizontally_and_keeps_the_panel_in_the_work_area() {
        let work = Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let size = Size {
            width: 320,
            height: 200,
        };
        let anchor = Rect {
            left: 1900,
            top: 100,
            right: 1910,
            bottom: 120,
        };
        let placed = place(size, anchor, work, 24);
        // Pulled left until the panel and its shadow both fit.
        assert_eq!(placed.right, work.right - 24);
        assert_eq!(placed.left, work.right - 24 - size.width);
        // A work area narrower than the panel keeps its leading edge on screen
        // and lets the panel run past the far edge, where nothing can fix it.
        for dpi in [96, 120, 144] {
            let shadow = shadow_outset(dpi);
            let panel = layout(&[item("A"), item("B")], Metrics::new(15, 420, dpi), 2000);
            let narrow = Rect {
                left: 0,
                top: 0,
                right: 300,
                bottom: 400,
            };
            let anchor = Rect {
                left: 10,
                top: 0,
                right: 50,
                bottom: 10,
            };
            let placed = place(panel.size(), anchor, narrow, shadow);
            assert_eq!(placed.left, narrow.left, "leading edge visible at {dpi}");
            assert_eq!(
                placed.right,
                narrow.left + 420,
                "panel not squeezed at {dpi}"
            );
            assert_eq!(placed.top, narrow.top + shadow, "shadow clear at {dpi}");
            // The shadow may leave the work area; the panel may not, and here it
            // is already as far inside as its width allows.
            assert!(window_rect(placed, shadow).left < narrow.left);
        }
    }

    #[test]
    fn submenus_cascade_right_and_flip_left_at_the_edge() {
        let work = Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let size = Size {
            width: 300,
            height: 200,
        };
        let row = Rect {
            left: 0,
            top: 100,
            right: 320,
            bottom: 126,
        };
        let parent = Rect {
            left: 0,
            top: 24,
            right: 320,
            bottom: 424,
        };
        // Level with the row, against the parent's right edge, overlapping it.
        assert_eq!(
            cascade(parent, row, size, work, 24, 96),
            Rect {
                left: 320 - 4,
                top: 100,
                right: 320 - 4 + 300,
                bottom: 300
            }
        );
        // A parent near the right edge flips the submenu to its left.
        let right_edge = Rect {
            left: 1500,
            top: 24,
            right: 1820,
            bottom: 424,
        };
        let left_row = Rect {
            left: 1500,
            top: 100,
            right: 1820,
            bottom: 126,
        };
        let flipped = cascade(right_edge, left_row, size, work, 24, 96);
        assert_eq!(flipped.left, right_edge.left - size.width + 4);
        assert_eq!(flipped.top, left_row.top);
        // The row's own position is clamped into the work area, so a submenu
        // opened from a row at the bottom edge slides up rather than off-screen.
        for dpi in [96, 120, 144] {
            let shadow = shadow_outset(dpi);
            let low_row = Rect {
                left: 0,
                top: work.bottom - menu_skin::px(26, dpi),
                right: 320,
                bottom: work.bottom,
            };
            let placed = cascade(parent, low_row, size, work, shadow, dpi);
            assert_eq!(placed.bottom, work.bottom - shadow, "clamped at {dpi}");
            assert!(
                placed.right + shadow <= work.right,
                "shadow inside at {dpi}"
            );
        }
    }

    #[test]
    fn every_row_rect_agrees_with_the_hit_test() {
        for dpi in [96, 120, 144] {
            let metrics = Metrics::new(15, 200, dpi);
            let rows = [item("Open"), separator(), disabled("Rename"), item("Close")];
            let mut panel = layout(&rows, metrics, 500);
            panel.offset = 1;
            panel.visible_rows = 2;
            let origin = Point { x: 40, y: 30 };
            // The rows the panel is showing have a rectangle, and every point of
            // it hit-tests back to that row; the rows it is not showing do not.
            for index in [1, 2] {
                let rect = row_rect(&rows, metrics, panel, origin, index).expect("visible row");
                assert_eq!(rect.left, origin.x);
                assert_eq!(rect.right, origin.x + panel.width);
                assert_eq!(
                    hit(
                        &rows,
                        metrics,
                        panel,
                        origin,
                        Point {
                            x: origin.x + 5,
                            y: rect.top
                        }
                    ),
                    Hit::Row(index)
                );
                assert_eq!(
                    hit(
                        &rows,
                        metrics,
                        panel,
                        origin,
                        Point {
                            x: origin.x + 5,
                            y: rect.bottom - 1
                        }
                    ),
                    Hit::Row(index)
                );
            }
            assert_eq!(row_rect(&rows, metrics, panel, origin, 0), None);
            assert_eq!(row_rect(&rows, metrics, panel, origin, 3), None);
            // The rows are stacked with no gap and no overlap.
            let first = row_rect(&rows, metrics, panel, origin, 1).unwrap();
            let second = row_rect(&rows, metrics, panel, origin, 2).unwrap();
            assert_eq!(first.bottom, second.top);
            assert_eq!(first.top, origin.y + metrics.padding);
        }
    }

    #[test]
    fn geometry_scales_with_the_display() {
        // Row heights and padding are the owner-drawn bar's own metrics, so a
        // popup and the bar it opens from agree at every display scale.
        for (dpi, row_height, rule_height, padding) in
            [(96, 26, 9, 2), (120, 32, 11, 3), (144, 40, 14, 3)]
        {
            let metrics = Metrics::new(15, 200, dpi);
            assert_eq!(
                (metrics.row, metrics.separator, metrics.padding),
                (row_height, rule_height, padding),
                "metrics at {dpi} DPI"
            );
            let rows = [item("Open"), separator(), item("Close")];
            let panel = layout(&rows, metrics, 1000);
            assert_eq!(panel.visible_rows, 3);
            assert_eq!(panel.height, 2 * row_height + rule_height + 2 * padding);
            assert_eq!(panel.width, 200);
            // The shadow ring the panel must clear scales with the display too.
            assert_eq!(shadow_outset(dpi), menu_skin::popup_outset(dpi));
        }
    }
}
