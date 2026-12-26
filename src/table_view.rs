//! Viewer of a table of a database: a grid with fixed names of columns and numbers of rows.
//! Only the visible cells are drawn, so it does not matter how many columns there are.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, glib, graphene, gsk, pango};

use crate::document::{Table, TableValue};
use crate::names::Typed;
use crate::sql::Shown;

/// Space on both sides of a text in a cell.
const PADDING: f32 = 6.0;
const MIN_WIDTH: f32 = 28.0;
/// A column gets this width at most by itself; the user can make it wider.
const MAX_WIDTH: f32 = 320.0;
/// The widest column after a double click on its border.
const MAX_FITTED: f32 = 2000.0;
/// Distance from a border of a column where it can be dragged.
const BORDER: f32 = 5.0;
const NULL: &str = "NULL";

const ACCENT: gdk::RGBA = gdk::RGBA::new(0.21, 0.52, 0.89, 1.0);
const FOUND: gdk::RGBA = gdk::RGBA::new(0.96, 0.76, 0.07, 0.35);

fn shown(value: &Option<TableValue>) -> &str {
    value.as_ref().map_or(NULL, |value| &value.shown)
}

/// The value contains what the user looks for.
fn contains(value: &Option<TableValue>, typed: &Typed) -> bool {
    typed.seen(&shown(value).to_lowercase()).contains(&typed.text)
}

/// Rows with the text in any column; all without a text.
fn matching_rows(table: &Table, typed: Option<&Typed>) -> Vec<usize> {
    let passes = |row: &usize| typed.is_none_or(|typed| table.rows[*row].iter().any(|value| contains(value, typed)));
    (0..table.rows.len()).filter(passes).collect()
}

/// The next cell with the text among the shown `rows`, row by row from the cell `from` and then
/// from the other end. The cell itself comes last.
fn find_cell(table: &Table, rows: &[usize], typed: &Typed, from: (usize, usize), forward: bool) -> Option<(usize, usize)> {
    let columns = table.columns.len();
    let count = rows.len() * columns;
    let start = from.0 * columns + from.1;
    (1..=count)
        .map(|step| if forward { (start + step) % count } else { (start + count - step) % count })
        .map(|index| (index / columns, index % columns))
        .find(|(row, column)| table.rows[rows[*row]].get(*column).is_some_and(|value| contains(value, typed)))
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Place {
    Cell(usize, usize),
    /// The right border of a column in the heading.
    Border(usize),
    Nothing,
}

/// What to do with the values of the row with this index.
type Then = Box<dyn FnOnce(&gtk::Window, usize, Vec<Option<TableValue>>)>;
type Callback = RefCell<Option<Box<dyn Fn()>>>;

mod imp {
    use super::*;

    #[derive(glib::Properties)]
    #[properties(wrapper_type = super::TableGrid)]
    pub struct TableGrid {
        #[property(get, set = Self::set_hadjustment, nullable, override_interface = gtk::Scrollable)]
        pub hadjustment: RefCell<Option<gtk::Adjustment>>,
        #[property(get, set = Self::set_vadjustment, nullable, override_interface = gtk::Scrollable)]
        pub vadjustment: RefCell<Option<gtk::Adjustment>>,
        #[property(get, set, override_interface = gtk::Scrollable, builder(gtk::ScrollablePolicy::Minimum))]
        pub hscroll_policy: Cell<gtk::ScrollablePolicy>,
        #[property(get, set, override_interface = gtk::Scrollable, builder(gtk::ScrollablePolicy::Minimum))]
        pub vscroll_policy: Cell<gtk::ScrollablePolicy>,
        pub table: RefCell<Arc<Table>>,
        /// Rows that pass the filter.
        pub rows: RefCell<Vec<usize>>,
        pub widths: RefCell<Vec<f32>>,
        /// Among the shown rows.
        pub cursor: Cell<(usize, usize)>,
        /// Cells with this text are coloured.
        pub marked: RefCell<Option<Typed>>,
        /// The column whose border is dragged and its width at the beginning.
        pub dragged: Cell<Option<(usize, f32)>>,
        pub on_move: Callback,
        pub on_open: Callback,
    }

    impl Default for TableGrid {
        fn default() -> Self {
            TableGrid {
                hadjustment: RefCell::default(),
                vadjustment: RefCell::default(),
                hscroll_policy: Cell::new(gtk::ScrollablePolicy::Minimum),
                vscroll_policy: Cell::new(gtk::ScrollablePolicy::Minimum),
                table: RefCell::new(Arc::new(Table { columns: Vec::new(), rows: Vec::new(), status: String::new() })),
                rows: RefCell::default(),
                widths: RefCell::default(),
                cursor: Cell::default(),
                marked: RefCell::default(),
                dragged: Cell::default(),
                on_move: RefCell::default(),
                on_open: RefCell::default(),
            }
        }
    }

    impl TableGrid {
        fn watch(&self, adjustment: Option<gtk::Adjustment>) -> Option<gtk::Adjustment> {
            let weak = self.obj().downgrade();
            if let Some(adjustment) = &adjustment {
                adjustment.connect_value_changed(move |_| {
                    if let Some(grid) = weak.upgrade() {
                        grid.queue_draw();
                    }
                });
            }
            adjustment
        }

        fn set_hadjustment(&self, adjustment: Option<gtk::Adjustment>) {
            self.hadjustment.replace(self.watch(adjustment));
            self.obj().configure();
        }

        fn set_vadjustment(&self, adjustment: Option<gtk::Adjustment>) {
            self.vadjustment.replace(self.watch(adjustment));
            self.obj().configure();
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for TableGrid {
        const NAME: &'static str = "SalamanderRsTableGrid";
        type Type = super::TableGrid;
        type ParentType = gtk::Widget;
        type Interfaces = (gtk::Scrollable,);
    }

    #[glib::derived_properties]
    impl ObjectImpl for TableGrid {
        fn constructed(&self) {
            self.parent_constructed();
            self.obj().setup();
        }
    }

    impl WidgetImpl for TableGrid {
        fn measure(&self, _orientation: gtk::Orientation, _for_size: i32) -> (i32, i32, i32, i32) {
            (100, 300, -1, -1)
        }

        fn size_allocate(&self, width: i32, height: i32, baseline: i32) {
            self.parent_size_allocate(width, height, baseline);
            self.obj().configure();
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            self.obj().draw(snapshot);
        }
    }

    impl ScrollableImpl for TableGrid {}
}

glib::wrapper! {
    pub struct TableGrid(ObjectSubclass<imp::TableGrid>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget, gtk::Scrollable;
}

impl TableGrid {
    fn new(table: Arc<Table>) -> TableGrid {
        let grid: TableGrid = glib::Object::new();
        let widths = (0..table.columns.len()).map(|column| grid.fitting_width(&table, column, MAX_WIDTH)).collect();
        grid.imp().widths.replace(widths);
        grid.imp().rows.replace(matching_rows(&table, None));
        grid.imp().table.replace(table);
        grid
    }

    fn setup(&self) {
        self.set_focusable(true);
        self.set_overflow(gtk::Overflow::Hidden);
        self.add_css_class("table-grid");
        self.connect_has_focus_notify(|grid| grid.queue_draw());

        let click = gtk::GestureClick::new();
        let weak = self.downgrade();
        click.connect_pressed(move |_, presses, x, y| {
            let Some(grid) = weak.upgrade() else { return };
            grid.grab_focus();
            match grid.place_at(x as f32, y as f32) {
                Place::Cell(row, column) => {
                    grid.move_to(row, column);
                    if presses == 2 {
                        grid.call(&grid.imp().on_open);
                    }
                }
                Place::Border(column) if presses == 2 => {
                    let width = grid.fitting_width(&grid.table(), column, MAX_FITTED);
                    grid.set_width(column, width);
                }
                _ => {}
            }
        });
        self.add_controller(click);

        let drag = gtk::GestureDrag::new();
        let weak = self.downgrade();
        drag.connect_drag_begin(move |_, x, y| {
            let Some(grid) = weak.upgrade() else { return };
            let dragged = match grid.place_at(x as f32, y as f32) {
                Place::Border(column) => Some((column, grid.imp().widths.borrow()[column])),
                _ => None,
            };
            grid.imp().dragged.set(dragged);
        });
        let weak = self.downgrade();
        drag.connect_drag_update(move |_, x, _| {
            let Some(grid) = weak.upgrade() else { return };
            if let Some((column, width)) = grid.imp().dragged.get().filter(|_| x != 0.0) {
                grid.set_width(column, width + x as f32);
            }
        });
        self.add_controller(drag);

        let motion = gtk::EventControllerMotion::new();
        let weak = self.downgrade();
        motion.connect_motion(move |_, x, y| {
            let Some(grid) = weak.upgrade() else { return };
            let border = matches!(grid.place_at(x as f32, y as f32), Place::Border(_));
            grid.set_cursor_from_name(border.then_some("col-resize"));
        });
        self.add_controller(motion);

        let keys = gtk::EventControllerKey::new();
        let weak = self.downgrade();
        keys.connect_key_pressed(move |_, key, _, modifiers| match weak.upgrade() {
            Some(grid) if grid.key(key, modifiers) => glib::Propagation::Stop,
            _ => glib::Propagation::Proceed,
        });
        self.add_controller(keys);
    }

    fn call(&self, callback: &Callback) {
        if let Some(callback) = &*callback.borrow() {
            callback();
        }
    }

    fn table(&self) -> Arc<Table> {
        Arc::clone(&self.imp().table.borrow())
    }

    // ---- Sizes ----

    fn layout(&self, text: &str) -> pango::Layout {
        let layout = self.create_pango_layout(Some(text));
        layout.set_single_paragraph_mode(true);
        layout
    }

    fn row_height(&self) -> f32 {
        self.layout("Áy").pixel_size().1 as f32 + 5.0
    }

    /// Width of the numbers of rows.
    fn margin(&self) -> f32 {
        let digits = self.table().rows.len().to_string().len().max(2);
        // The number of the current row is bold.
        let layout = self.layout(&"0".repeat(digits));
        layout.set_attributes(Some(&bold()));
        layout.pixel_size().0 as f32 + 2.0 * PADDING + 4.0
    }

    /// The width for the name and the longest value of the column.
    fn fitting_width(&self, table: &Table, column: usize, max: f32) -> f32 {
        let values = table.rows.iter().filter_map(|row| row.get(column)).map(shown);
        let longest = values.max_by_key(|text| text.chars().count()).unwrap_or_default();
        let name = self.layout(&table.columns[column].name);
        name.set_attributes(Some(&bold()));
        let width = name.pixel_size().0.max(self.layout(longest).pixel_size().0) as f32;
        // The longest text need not be the widest one.
        (width * 1.05 + 2.0 * PADDING + 2.0).clamp(MIN_WIDTH, max).round()
    }

    fn set_width(&self, column: usize, width: f32) {
        self.imp().widths.borrow_mut()[column] = width.max(MIN_WIDTH).round();
        self.configure();
        self.queue_draw();
    }

    /// Tells the scroll bars how large the table is.
    fn configure(&self) {
        let imp = self.imp();
        let set = |adjustment: &RefCell<Option<gtk::Adjustment>>, size: f32, page: f32, step: f32| {
            let adjustment = adjustment.borrow().clone();
            if let Some(adjustment) = adjustment {
                let page = f64::from(page.max(0.0));
                let size = f64::from(size).max(page);
                let value = adjustment.value().clamp(0.0, size - page);
                adjustment.configure(value, 0.0, size, f64::from(step), page * 0.9, page);
            }
        };
        let row = self.row_height();
        let rows = imp.rows.borrow().len() as f32;
        let widths: f32 = imp.widths.borrow().iter().sum();
        set(&imp.vadjustment, rows * row, self.height() as f32 - row, 3.0 * row);
        set(&imp.hadjustment, widths, self.width() as f32 - self.margin(), 60.0);
    }

    /// Whole pixels, so that texts stay sharp.
    fn offset(&self) -> (f32, f32) {
        let value = |adjustment: &RefCell<Option<gtk::Adjustment>>| {
            adjustment.borrow().as_ref().map_or(0.0, |adjustment| adjustment.value().round() as f32)
        };
        (value(&self.imp().hadjustment), value(&self.imp().vadjustment))
    }

    fn place_at(&self, x: f32, y: f32) -> Place {
        let (left, top) = self.offset();
        let (margin, height) = (self.margin(), self.row_height());
        let widths = self.imp().widths.borrow();
        let mut right = margin - left;
        let heading = y < height;
        for (column, width) in widths.iter().enumerate() {
            right += width;
            if heading && x > margin && (x - right).abs() <= BORDER {
                return Place::Border(column);
            }
            if !heading && x >= margin && x < right {
                let row = ((y - height + top) / height) as usize;
                return if row < self.imp().rows.borrow().len() { Place::Cell(row, column) } else { Place::Nothing };
            }
        }
        Place::Nothing
    }

    // ---- Cursor ----

    /// The current row and column of the table.
    fn current(&self) -> Option<(usize, usize)> {
        let (row, column) = self.imp().cursor.get();
        let row = *self.imp().rows.borrow().get(row)?;
        (column < self.table().rows[row].len()).then_some((row, column))
    }

    fn move_to(&self, row: usize, column: usize) {
        let imp = self.imp();
        let (rows, columns) = (imp.rows.borrow().len(), imp.widths.borrow().len());
        let (row, column) = (row.min(rows.saturating_sub(1)), column.min(columns.saturating_sub(1)));
        imp.cursor.set((row, column));
        let height = self.row_height();
        let left: f32 = imp.widths.borrow()[..column].iter().sum();
        let width = imp.widths.borrow().get(column).copied().unwrap_or(0.0);
        let show = |adjustment: &RefCell<Option<gtk::Adjustment>>, from: f32, to: f32| {
            let adjustment = adjustment.borrow().clone();
            if let Some(adjustment) = adjustment {
                adjustment.clamp_page(f64::from(from), f64::from(to));
            }
        };
        show(&imp.vadjustment, row as f32 * height, (row + 1) as f32 * height);
        // The beginning of a value goes before its end.
        let page = (self.width() as f32 - self.margin()).max(1.0);
        show(&imp.hadjustment, left, left + width.min(page));
        self.queue_draw();
        self.call(&imp.on_move);
    }

    fn key(&self, key: gdk::Key, modifiers: gdk::ModifierType) -> bool {
        use gdk::{Key, ModifierType};
        if modifiers.intersects(ModifierType::ALT_MASK | ModifierType::SHIFT_MASK) {
            return false;
        }
        let ctrl = modifiers.contains(ModifierType::CONTROL_MASK);
        let (row, column) = self.imp().cursor.get();
        let page = ((self.height() as f32 / self.row_height()) as usize).saturating_sub(2).max(1);
        let last = usize::MAX;
        let (row, column) = match key {
            Key::Up | Key::KP_Up => (if ctrl { 0 } else { row.saturating_sub(1) }, column),
            Key::Down | Key::KP_Down => (if ctrl { last } else { row + 1 }, column),
            Key::Left | Key::KP_Left => (row, if ctrl { 0 } else { column.saturating_sub(1) }),
            Key::Right | Key::KP_Right => (row, if ctrl { last } else { column + 1 }),
            Key::Page_Up | Key::KP_Page_Up => (row.saturating_sub(page), column),
            Key::Page_Down | Key::KP_Page_Down => (row + page, column),
            Key::Home | Key::KP_Home => (if ctrl { 0 } else { row }, 0),
            Key::End | Key::KP_End => (if ctrl { last } else { row }, last),
            Key::Return | Key::KP_Enter => {
                self.call(&self.imp().on_open);
                return true;
            }
            _ => return false,
        };
        self.move_to(row, column);
        true
    }

    // ---- Search and filter ----

    /// Colours the cells with the text, and with `only` hides the rows without it.
    fn look_for(&self, typed: Option<Typed>, only: bool) {
        let imp = self.imp();
        let table = self.table();
        let (row, column) = imp.cursor.get();
        let current = imp.rows.borrow().get(row).copied();
        let rows = matching_rows(&table, typed.as_ref().filter(|_| only));
        // The cursor stays at its row, or goes to the first cell found.
        let kept = current.and_then(|current| rows.iter().position(|row| *row == current)).map(|row| (row, column));
        let first = || find_cell(&table, &rows, typed.as_ref()?, (rows.len().checked_sub(1)?, table.columns.len() - 1), true);
        let (row, column) = kept.or_else(first).unwrap_or((0, column));
        imp.rows.replace(rows);
        imp.marked.replace(typed);
        self.configure();
        self.move_to(row, column);
    }

    /// False when there is no such cell.
    fn find(&self, typed: &Typed, forward: bool) -> bool {
        let found = find_cell(&self.table(), &self.imp().rows.borrow(), typed, self.imp().cursor.get(), forward);
        if let Some((row, column)) = found {
            self.move_to(row, column);
        }
        found.is_some()
    }

    // ---- Drawing ----

    fn draw(&self, snapshot: &gtk::Snapshot) {
        let imp = self.imp();
        let (width, height) = (self.width() as f32, self.height() as f32);
        let color = self.color();
        let faded = |alpha: f32| gdk::RGBA::new(color.red(), color.green(), color.blue(), alpha);
        let (line, dim, tint) = (faded(0.15), faded(0.55), faded(0.07));
        let table = self.table();
        let rows = imp.rows.borrow();
        let widths = imp.widths.borrow();
        let marked = imp.marked.borrow();
        let (left, top) = self.offset();
        let (margin, row_height) = (self.margin(), self.row_height());
        let rect = graphene::Rect::new;
        let text = |text: &str, x: f32, y: f32, width: f32, right: bool, strong: bool, color: &gdk::RGBA| {
            let layout = self.layout(text);
            if strong {
                layout.set_attributes(Some(&bold()));
            }
            layout.set_width(((width - 2.0 * PADDING).max(1.0) * pango::SCALE as f32) as i32);
            layout.set_ellipsize(pango::EllipsizeMode::End);
            if right {
                layout.set_alignment(pango::Alignment::Right);
            }
            snapshot.save();
            snapshot.translate(&graphene::Point::new(x + PADDING, y + 2.0));
            snapshot.append_layout(&layout, color);
            snapshot.restore();
        };

        let first = (top / row_height) as usize;
        let last = rows.len().min(((top + height) / row_height) as usize + 1);
        let row_top = |row: usize| row_height + row as f32 * row_height - top;
        // Visible columns with their left sides.
        let mut x = margin - left;
        let mut columns = Vec::new();
        for (column, width_of) in widths.iter().enumerate() {
            if x + width_of > margin && x < width {
                columns.push((column, x, *width_of));
            }
            x += width_of;
        }
        let table_right = x.min(width);
        let cursor = imp.cursor.get();

        snapshot.push_clip(&rect(margin, row_height, (width - margin).max(0.0), (height - row_height).max(0.0)));
        for row in first..last {
            let y = row_top(row);
            if row == cursor.0 {
                snapshot.append_color(&tint, &rect(margin, y, table_right - margin, row_height));
            }
            let values = &table.rows[rows[row]];
            for (column, x, width) in &columns {
                let Some(value) = values.get(*column) else { continue };
                if marked.as_ref().is_some_and(|typed| contains(value, typed)) {
                    snapshot.append_color(&FOUND, &rect(*x, y, *width, row_height));
                }
                let color = if value.is_some() { &color } else { &dim };
                text(shown(value), *x, y, *width, table.columns[*column].right, false, color);
                snapshot.append_color(&line, &rect(x + width - 1.0, y, 1.0, row_height));
            }
            snapshot.append_color(&line, &rect(margin, y + row_height - 1.0, table_right - margin, 1.0));
            if let Some((_, x, width)) = columns.iter().find(|(column, ..)| (row, *column) == cursor) {
                let outline = gsk::RoundedRect::from_rect(rect(x - 1.0, y - 1.0, width + 1.0, row_height + 1.0), 0.0);
                let mut accent = ACCENT;
                accent.set_alpha(if self.has_focus() { 1.0 } else { 0.5 });
                snapshot.append_border(&outline, &[2.0; 4], &[accent; 4]);
            }
        }
        snapshot.pop();

        // Numbers of rows are those in the table, also when some are hidden.
        snapshot.push_clip(&rect(0.0, row_height, margin, (height - row_height).max(0.0)));
        for row in first..last {
            let y = row_top(row);
            snapshot.append_color(&tint, &rect(0.0, y, margin, row_height));
            text(&(rows[row] + 1).to_string(), 0.0, y, margin, true, row == cursor.0, &dim);
            snapshot.append_color(&line, &rect(0.0, y + row_height - 1.0, margin, 1.0));
        }
        snapshot.pop();
        snapshot.append_color(&tint, &rect(0.0, 0.0, table_right.max(margin), row_height));
        snapshot.push_clip(&rect(margin, 0.0, (width - margin).max(0.0), row_height));
        for (column, x, width) in &columns {
            text(&table.columns[*column].name, *x, 0.0, *width, false, true, &color);
            snapshot.append_color(&line, &rect(x + width - 1.0, 0.0, 1.0, row_height));
        }
        snapshot.pop();
        snapshot.append_color(&dim, &rect(0.0, row_height - 1.0, table_right.max(margin), 1.0));
        snapshot.append_color(&dim, &rect(margin - 1.0, 0.0, 1.0, height.min(row_top(rows.len()).max(row_height))));

        if rows.is_empty() {
            let message = if table.rows.is_empty() { "Tabulka je prázdná" } else { "Žádný řádek neodpovídá filtru" };
            let layout = self.layout(message);
            let (text_width, _) = layout.pixel_size();
            snapshot.translate(&graphene::Point::new(((width - text_width as f32) / 2.0).max(0.0).round(), 3.0 * row_height));
            snapshot.append_layout(&layout, &dim);
        }
    }
}

fn bold() -> pango::AttrList {
    let attributes = pango::AttrList::new();
    attributes.insert(pango::AttrInt::new_weight(pango::Weight::Bold));
    attributes
}

/// GTK takes a zero character for the end of a text.
fn without_zeros(text: &str) -> String {
    text.replace('\0', "\u{2400}")
}

/// Shows a whole value, also with its line breaks.
fn show_whole(parent: &gtk::Window, title: &str, text: &str, note: Option<&str>) {
    let window = gtk::Window::builder().transient_for(parent).modal(true).title(title).default_width(640).default_height(400).build();
    let view = gtk::TextView::new();
    view.set_editable(false);
    view.set_wrap_mode(gtk::WrapMode::WordChar);
    for set in [gtk::TextView::set_left_margin, gtk::TextView::set_right_margin, gtk::TextView::set_top_margin, gtk::TextView::set_bottom_margin] {
        set(&view, 8);
    }
    let buffer = view.buffer();
    buffer.set_text(&without_zeros(text));
    buffer.place_cursor(&buffer.start_iter());
    let scrolled = gtk::ScrolledWindow::new();
    scrolled.set_vexpand(true);
    scrolled.set_child(Some(&view));
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.append(&scrolled);
    if let Some(note) = note {
        let label = gtk::Label::new(Some(note));
        label.set_xalign(0.0);
        label.set_wrap(true);
        label.set_margin_top(6);
        label.set_margin_bottom(6);
        label.set_margin_start(8);
        label.set_margin_end(8);
        content.append(&label);
    }
    window.set_child(Some(&content));
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak = window.downgrade();
    keys.connect_key_pressed(move |_, key, _, _| {
        let Some(window) = weak.upgrade().filter(|_| key == gdk::Key::Escape) else { return glib::Propagation::Proceed };
        window.close();
        glib::Propagation::Stop
    });
    window.add_controller(keys);
    window.present();
    view.grab_focus();
}

/// Why a value is not whole.
const ONLY_BEGINNING: &str = "Jen začátek hodnoty: je příliš dlouhá, nebo tabulka nemá klíč, podle kterého by se dala dočíst.";

/// Opens the table in a window of its own. Keys: Esc closes, Ctrl+F/F7 search, F filters the
/// rows, F3/Shift+F3 next/previous, Enter shows the whole value, Ctrl+C copies it and
/// Ctrl+Shift+C the row.
pub fn open(parent: &gtk::ApplicationWindow, title: &str, shown_table: Shown) {
    let window = gtk::Window::builder()
        .transient_for(parent)
        .modal(false)
        .title(format!("Prohlížeč — {title}"))
        .default_width(1000)
        .default_height(650)
        .build();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 6);
    content.set_margin_top(6);
    content.set_margin_bottom(6);
    content.set_margin_start(6);
    content.set_margin_end(6);

    let entry = gtk::SearchEntry::new();
    entry.set_hexpand(true);
    entry.set_placeholder_text(Some("Hledat (Enter/F3 další, Shift+F3 předchozí)"));
    let only = gtk::CheckButton::with_mnemonic("_Jen odpovídající řádky");
    only.set_tooltip_text(Some("Skryje řádky, ve kterých text není (F)"));
    let previous = gtk::Button::from_icon_name("go-up-symbolic");
    previous.set_tooltip_text(Some("Předchozí (Shift+F3)"));
    let next = gtk::Button::from_icon_name("go-down-symbolic");
    next.set_tooltip_text(Some("Další (F3)"));
    let search = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    search.append(&entry);
    search.append(&only);
    search.append(&previous);
    search.append(&next);
    let revealer = gtk::Revealer::new();
    revealer.set_child(Some(&search));
    content.append(&revealer);

    let value = gtk::Label::new(None);
    value.set_xalign(0.0);
    value.set_ellipsize(pango::EllipsizeMode::End);
    value.set_single_line_mode(true);
    content.append(&value);

    let shown_table = Arc::new(shown_table);
    let table = Arc::clone(&shown_table.table);
    let grid = TableGrid::new(Arc::clone(&table));
    let scrolled = gtk::ScrolledWindow::new();
    scrolled.set_vexpand(true);
    scrolled.set_overlay_scrolling(false);
    scrolled.set_child(Some(&grid));
    let frame = gtk::Frame::new(None);
    frame.set_child(Some(&scrolled));
    content.append(&frame);

    let status = gtk::Label::new(None);
    status.set_xalign(0.0);
    status.set_ellipsize(pango::EllipsizeMode::End);
    content.append(&status);
    window.set_child(Some(&content));

    let show_status = {
        let (grid, status, table) = (grid.downgrade(), status.downgrade(), Arc::clone(&table));
        move || {
            let (Some(grid), Some(status)) = (grid.upgrade(), status.upgrade()) else { return };
            let shown = grid.imp().rows.borrow().len();
            let filtered = match shown == table.rows.len() {
                true => String::new(),
                false => format!("vyfiltrováno {shown} z {} načtených; ", table.rows.len()),
            };
            status.set_text(&format!("{filtered}{}   (Ctrl+F hledat, F filtr, Enter celá hodnota, Ctrl+C kopírovat, Esc zavřít)", table.status));
        }
    };
    let look = {
        let (grid, entry, only) = (grid.downgrade(), entry.downgrade(), only.downgrade());
        let show_status = show_status.clone();
        Rc::new(move || {
            let (Some(grid), Some(entry), Some(only)) = (grid.upgrade(), entry.upgrade(), only.upgrade()) else { return };
            let text = entry.text();
            grid.look_for((!text.is_empty()).then(|| Typed::new(&text)), only.is_active());
            show_status();
        })
    };
    {
        // Not `search-changed`, which comes only after a pause in typing.
        let typed = Rc::clone(&look);
        entry.connect_changed(move |_| typed());
        only.connect_toggled(move |_| look());
    }
    let find = {
        let (grid, entry) = (grid.downgrade(), entry.downgrade());
        Rc::new(move |forward: bool| {
            let (Some(grid), Some(entry)) = (grid.upgrade(), entry.upgrade()) else { return };
            let text = entry.text();
            if !text.is_empty() && !grid.find(&Typed::new(&text), forward) {
                grid.error_bell();
            }
        })
    };
    {
        let (forward, back) = (Rc::clone(&find), Rc::clone(&find));
        next.connect_clicked(move |_| forward(true));
        previous.connect_clicked(move |_| back(false));
    }
    let show_value = {
        let (weak, value) = (grid.downgrade(), value.downgrade());
        move || {
            let (Some(grid), Some(value)) = (weak.upgrade(), value.upgrade()) else { return };
            let table = grid.table();
            let text = grid.current().map(|(row, column)| format!("{}: {}", table.columns[column].name, shown(&table.rows[row][column])));
            let text = text.unwrap_or_default();
            value.set_text(&text);
            grid.update_property(&[gtk::accessible::Property::Label(&text)]);
        }
    };
    show_value();
    grid.imp().on_move.replace(Some(Box::new(show_value)));
    // Gives the values of the current row as they are in the table to `then`, with the text for
    // the status line; long ones have to be read first.
    let read: Rc<dyn Fn(Vec<usize>, Then)> = {
        let (weak_grid, weak_status, weak_window) = (grid.downgrade(), status.downgrade(), window.downgrade());
        let shown_table = Arc::clone(&shown_table);
        let show_status = show_status.clone();
        let reading = Rc::new(Cell::new(false));
        Rc::new(move |columns: Vec<usize>, then: Then| {
            let (Some(grid), Some(status)) = (weak_grid.upgrade(), weak_status.upgrade()) else { return };
            let Some((row, _)) = grid.current().filter(|_| !reading.get()) else { return };
            reading.set(true);
            let (sender, receiver) = async_channel::bounded(1);
            let source = Arc::clone(&shown_table);
            let is_read = source.is_read(row, &columns);
            let work = move || drop(sender.send_blocking(source.values(row, &columns)));
            if is_read {
                work();
            } else {
                status.set_text("Dočítám celou hodnotu…");
                std::thread::spawn(work);
            }
            let (weak_window, reading, show_status) = (weak_window.clone(), Rc::clone(&reading), show_status.clone());
            glib::spawn_future_local(async move {
                let result = receiver.recv().await;
                reading.set(false);
                show_status();
                let (Ok(result), Some(window)) = (result, weak_window.upgrade()) else { return };
                match result {
                    Ok(values) => then(&window, row, values),
                    Err(error) => {
                        let message = format!("Celou hodnotu nelze přečíst: {error}");
                        gtk::AlertDialog::builder().modal(true).message(message).build().show(Some(&window));
                    }
                }
            });
        })
    };
    {
        let (weak, read) = (grid.downgrade(), Rc::clone(&read));
        grid.imp().on_open.replace(Some(Box::new(move || {
            let Some((grid, (_, column))) = weak.upgrade().and_then(|grid| grid.current().map(|current| (grid, current))) else { return };
            let name = grid.table().columns[column].name.clone();
            read(vec![column], Box::new(move |window, row, values| {
                let value = values.into_iter().next().flatten();
                let note = value.as_ref().filter(|value| value.cut).map(|_| ONLY_BEGINNING);
                show_whole(window, &format!("{name} — řádek {}", row + 1), value.as_ref().map_or(NULL, TableValue::raw), note);
            }));
        })));
    }

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak_window = window.downgrade();
    let (weak_grid, weak_entry, weak_only, weak_revealer) = (grid.downgrade(), entry.downgrade(), only.downgrade(), revealer.downgrade());
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        use gdk::{Key, ModifierType};
        let (Some(window), Some(grid), Some(entry), Some(only), Some(revealer)) =
            (weak_window.upgrade(), weak_grid.upgrade(), weak_entry.upgrade(), weak_only.upgrade(), weak_revealer.upgrade())
        else {
            return glib::Propagation::Proceed;
        };
        // A context menu has its own keys.
        let focus = gtk::prelude::GtkWindowExt::focus(&window);
        if focus.is_some_and(|widget| widget.ancestor(gtk::Popover::static_type()).is_some()) {
            return glib::Propagation::Proceed;
        }
        let ctrl = modifiers.contains(ModifierType::CONTROL_MASK);
        let shift = modifiers.contains(ModifierType::SHIFT_MASK);
        let alt = modifiers.contains(ModifierType::ALT_MASK);
        let typing = entry.has_focus() || entry.focus_child().is_some();
        let begin = || {
            revealer.set_reveal_child(true);
            entry.grab_focus();
            entry.select_region(0, -1);
        };
        match key {
            Key::Escape if revealer.reveals_child() => {
                only.set_active(false);
                entry.set_text("");
                revealer.set_reveal_child(false);
                grid.grab_focus();
            }
            Key::Escape => window.close(),
            Key::f | Key::F if ctrl => begin(),
            Key::F7 => begin(),
            Key::F3 => find(!shift),
            Key::f | Key::F if !alt && !typing => {
                only.set_active(true);
                begin();
            }
            Key::Return | Key::KP_Enter if typing && !only.is_active() => find(!shift),
            Key::Return | Key::KP_Enter | Key::Down | Key::KP_Down if typing => {
                grid.grab_focus();
            }
            Key::c | Key::C if ctrl && grid.has_focus() => {
                let Some((_, column)) = grid.current() else { return glib::Propagation::Stop };
                let columns = if shift { (0..grid.table().columns.len()).collect() } else { vec![column] };
                let shown_table = Arc::clone(&shown_table);
                read(columns, Box::new(move |window, _, values| {
                    let text = match shift {
                        true => shown_table.row_text(&values),
                        false => values.iter().flatten().map(TableValue::raw).collect(),
                    };
                    window.clipboard().set_text(&without_zeros(&text));
                    if values.iter().flatten().any(|value| value.cut) {
                        let message = format!("Zkopírováno. {ONLY_BEGINNING}");
                        gtk::AlertDialog::builder().modal(true).message(message).build().show(Some(window));
                    }
                }));
            }
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    });
    window.add_controller(keys);

    show_status();
    window.present();
    grid.grab_focus();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::TableColumn;

    fn table() -> Table {
        let row = |cells: [&str; 2]| cells.map(|cell| (cell != "-").then(|| TableValue::new(cell.to_owned(), false))).into();
        Table {
            columns: ["jméno", "město"].map(|name| TableColumn { name: name.to_owned(), right: false }).into(),
            rows: vec![row(["Žofie", "Praha"]), row(["Karel", "-"]), row(["Jan", "Žďár"]), row(["Prokop", "Brno"])],
            status: String::new(),
        }
    }

    #[test]
    fn filter_of_rows() {
        let rows = |text: &str| matching_rows(&table(), Some(&Typed::new(text)));
        assert_eq!(matching_rows(&table(), None), [0, 1, 2, 3]);
        assert_eq!(rows("PR"), [0, 3]);
        assert_eq!(rows("zdar"), [2]);
        assert_eq!(rows("ž"), [0, 2]);
        assert_eq!(rows("null"), [1]);
        assert!(rows("neni").is_empty());
    }

    #[test]
    fn search_goes_around() {
        let table = table();
        let find = |rows: &[usize], text: &str, from, forward| find_cell(&table, rows, &Typed::new(text), from, forward);
        let all = [0, 1, 2, 3];
        assert_eq!(find(&all, "pr", (0, 0), true), Some((0, 1)));
        assert_eq!(find(&all, "pr", (0, 1), true), Some((3, 0)));
        assert_eq!(find(&all, "pr", (3, 0), true), Some((0, 1)));
        assert_eq!(find(&all, "pr", (0, 1), false), Some((3, 0)));
        // The only one is found again.
        assert_eq!(find(&all, "brno", (3, 1), true), Some((3, 1)));
        // Only among the shown rows, with their positions.
        assert_eq!(find(&[2, 3], "pr", (0, 0), true), Some((1, 0)));
        assert_eq!(find(&[], "pr", (0, 0), true), None);
    }
}
