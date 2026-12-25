//! Widget drawing the size map of a directory (see `treemap.rs`).

use std::cell::{Cell as StdCell, RefCell};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, glib, graphene, gsk, pango};

use crate::model::format_bytes;
use crate::treemap::{cell_at, cell_path, layout, Category, Cell, Metrics, Node, NodeKind, Rect};

const PADDING: f32 = 4.0;
/// Smallest side of the frame around the selection.
const MIN_FRAME: f32 = 14.0;

fn category_color(category: Category) -> gdk::RGBA {
    let (red, green, blue) = match category {
        Category::Video => (0xe8, 0x7d, 0x7d),
        Category::Image => (0x7f, 0xb8, 0xf0),
        Category::Audio => (0xcf, 0x96, 0xe6),
        Category::Archive => (0xe5, 0xa8, 0x6b),
        Category::Document => (0x9f, 0xd0, 0x82),
        Category::Code => (0x72, 0xcc, 0xc6),
        Category::Program => (0xec, 0xd0, 0x7a),
        Category::Other => (0xb9, 0xbe, 0xc9),
    };
    gdk::RGBA::new(red as f32 / 255.0, green as f32 / 255.0, blue as f32 / 255.0, 1.0)
}

/// Text on the colours above, in light and dark themes alike.
const TEXT: gdk::RGBA = gdk::RGBA::new(0.09, 0.10, 0.13, 1.0);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Step {
    /// The directory around the selection.
    Out,
    /// The largest item inside the selected directory.
    In,
    Larger,
    Smaller,
}

/// What is selected; the path is relative to the shown directory.
#[derive(Clone, Debug)]
pub struct Selected {
    pub path: PathBuf,
    pub is_dir: bool,
    pub size: u64,
    pub files: u64,
}

type Callback = RefCell<Option<Box<dyn Fn()>>>;

mod imp {
    use super::*;

    pub struct SizeMap {
        pub tree: RefCell<Node>,
        /// The shown directory inside `tree`.
        pub shown: RefCell<PathBuf>,
        pub cells: RefCell<Vec<Cell>>,
        pub selected: RefCell<Option<PathBuf>>,
        pub hovered: StdCell<Option<usize>>,
        pub placeholder: RefCell<String>,
        /// Everything except the selection and the item under the pointer.
        pub drawing: RefCell<Option<gsk::RenderNode>>,
        pub on_select: Callback,
        pub on_pick: Callback,
        pub on_activate: Callback,
    }

    impl Default for SizeMap {
        fn default() -> Self {
            SizeMap {
                tree: RefCell::new(Node::directory(OsString::new())),
                shown: RefCell::default(),
                cells: RefCell::default(),
                selected: RefCell::default(),
                hovered: StdCell::new(None),
                placeholder: RefCell::default(),
                drawing: RefCell::default(),
                on_select: RefCell::default(),
                on_pick: RefCell::default(),
                on_activate: RefCell::default(),
            }
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for SizeMap {
        const NAME: &'static str = "SalamanderRsSizeMap";
        type Type = super::SizeMap;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for SizeMap {
        fn constructed(&self) {
            self.parent_constructed();
            self.obj().setup();
        }
    }

    impl WidgetImpl for SizeMap {
        fn measure(&self, orientation: gtk::Orientation, _for_size: i32) -> (i32, i32, i32, i32) {
            let natural = if orientation == gtk::Orientation::Horizontal { 300 } else { 200 };
            (50, natural, -1, -1)
        }

        fn size_allocate(&self, width: i32, height: i32, baseline: i32) {
            self.parent_size_allocate(width, height, baseline);
            self.obj().refresh();
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            self.obj().draw(snapshot);
        }
    }
}

glib::wrapper! {
    pub struct SizeMap(ObjectSubclass<imp::SizeMap>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

fn bounds(rect: &Rect) -> graphene::Rect {
    graphene::Rect::new(rect.x, rect.y, rect.width, rect.height)
}

/// File names may contain line breaks and other control characters.
fn printable(text: &str) -> String {
    text.chars().map(|ch| if ch.is_control() { ' ' } else { ch }).collect()
}

fn title(cell: &Cell) -> String {
    match cell.kind {
        NodeKind::Rest => format!("{} menších položek", cell.files),
        _ => printable(&cell.name.to_string_lossy()),
    }
}

impl SizeMap {
    pub fn new() -> SizeMap {
        let map: SizeMap = glib::Object::builder()
            .property("focusable", true)
            .property("hexpand", true)
            .property("vexpand", true)
            .property("overflow", gtk::Overflow::Hidden)
            .property("has-tooltip", true)
            .build();
        map.add_css_class("size-map");
        map
    }

    fn setup(&self) {
        let click = gtk::GestureClick::new();
        click.connect_pressed(glib::clone!(
            #[weak(rename_to = map)]
            self,
            move |_, presses, x, y| {
                map.grab_focus();
                if map.pick_at(x, y) && presses == 2 {
                    map.activate_selected();
                }
            }
        ));
        self.add_controller(click);

        let motion = gtk::EventControllerMotion::new();
        motion.connect_motion(glib::clone!(
            #[weak(rename_to = map)]
            self,
            move |_, x, y| {
                let hovered = cell_at(&map.imp().cells.borrow(), x as f32, y as f32);
                if map.imp().hovered.replace(hovered) != hovered {
                    map.queue_draw();
                }
            }
        ));
        motion.connect_leave(glib::clone!(
            #[weak(rename_to = map)]
            self,
            move |_| {
                if map.imp().hovered.take().is_some() {
                    map.queue_draw();
                }
            }
        ));
        self.add_controller(motion);

        self.connect_query_tooltip(|map, x, y, _, tooltip| {
            let cells = map.imp().cells.borrow();
            let Some(index) = cell_at(&cells, x as f32, y as f32) else {
                return false;
            };
            let cell = &cells[index];
            let name = match cell_path(&cells, index) {
                Some(path) => printable(&path.to_string_lossy()),
                None => title(cell),
            };
            let mut text = format!("{name}\n{}, {}", format_bytes(cell.size), map.share(cell.size));
            if cell.kind == NodeKind::Directory {
                text.push_str(&format!(", souborů: {}", cell.files));
            }
            tooltip.set_text(Some(&text));
            tooltip.set_tip_area(&gdk::Rectangle::new(
                cell.rect.x as i32,
                cell.rect.y as i32,
                cell.rect.width as i32,
                cell.rect.height as i32,
            ));
            true
        });
        self.connect_has_focus_notify(|map| map.queue_draw());

        // Fonts and colours of the theme are part of the prepared drawing.
        let Some(settings) = gtk::Settings::default() else { return };
        for property in ["gtk-theme-name", "gtk-application-prefer-dark-theme", "gtk-font-name", "gtk-xft-dpi"] {
            let weak = self.downgrade();
            settings.connect_notify_local(Some(property), move |_, _| {
                let weak = weak.clone();
                // The style of the widget is updated only after the setting.
                glib::timeout_add_local_once(std::time::Duration::from_millis(50), move || {
                    if let Some(map) = weak.upgrade() {
                        map.refresh();
                    }
                });
            });
        }
    }

    /// Called when the selection changes.
    pub fn connect_select(&self, callback: impl Fn() + 'static) {
        *self.imp().on_select.borrow_mut() = Some(Box::new(callback));
    }

    /// Called when the user selects an item in the map itself.
    pub fn connect_picked(&self, callback: impl Fn() + 'static) {
        *self.imp().on_pick.borrow_mut() = Some(Box::new(callback));
    }

    /// Called on a double click.
    pub fn connect_activated(&self, callback: impl Fn() + 'static) {
        *self.imp().on_activate.borrow_mut() = Some(Box::new(callback));
    }

    fn activate_selected(&self) {
        if let Some(callback) = self.imp().on_activate.borrow().as_ref() {
            callback();
        }
    }

    /// Text shown while there is nothing to draw.
    pub fn set_placeholder(&self, text: &str) {
        *self.imp().placeholder.borrow_mut() = text.to_owned();
        self.queue_draw();
    }

    pub fn set_tree(&self, tree: Node) {
        *self.imp().tree.borrow_mut() = tree;
        self.imp().shown.borrow_mut().clear();
        self.refresh();
    }

    /// Adds parts of the tree; call [`Self::refresh`] to show them.
    pub fn insert(&self, nodes: Vec<Node>) {
        let mut tree = self.imp().tree.borrow_mut();
        for node in nodes {
            tree.insert(node);
        }
    }

    /// Shows a subdirectory of the tree; false when the tree does not have it.
    pub fn show_directory(&self, relative: &Path) -> bool {
        if self.imp().tree.borrow().find(relative).is_none() {
            return false;
        }
        if *self.imp().shown.borrow() != relative {
            *self.imp().shown.borrow_mut() = relative.to_path_buf();
            self.refresh();
        }
        true
    }

    /// Size and number of files of the shown directory.
    pub fn totals(&self) -> (u64, u64) {
        let tree = self.imp().tree.borrow();
        tree.find(&self.imp().shown.borrow()).map_or((0, 0), |node| (node.size, node.files))
    }

    /// Share of the shown directory, e.g. "12.5 %".
    pub fn share(&self, size: u64) -> String {
        let (total, _) = self.totals();
        let percent = if total == 0 { 0.0 } else { size as f64 * 100.0 / total as f64 };
        format!("{percent:.1} %")
    }

    fn selected_index(&self, cells: &[Cell]) -> Option<usize> {
        let selected = self.imp().selected.borrow();
        let selected = selected.as_ref()?;
        let name = selected.file_name()?;
        (0..cells.len()).find(|&index| cells[index].name == name && cell_path(cells, index).as_ref() == Some(selected))
    }

    /// Path of the selection, even when the tree does not have it.
    pub fn selected_path(&self) -> Option<PathBuf> {
        self.imp().selected.borrow().clone()
    }

    /// The selected item, also when it is too small to be drawn.
    pub fn selected(&self) -> Option<Selected> {
        let path = self.selected_path()?;
        let name = path.file_name()?;
        let tree = self.imp().tree.borrow();
        let parent = tree.find(&self.imp().shown.borrow())?.find(path.parent()?)?;
        let node = parent.children.iter().find(|child| child.kind != NodeKind::Rest && child.name == name)?;
        Some(Selected {
            is_dir: node.kind == NodeKind::Directory,
            size: node.size,
            files: node.files,
            path,
        })
    }

    pub fn select(&self, path: Option<PathBuf>) {
        *self.imp().selected.borrow_mut() = path;
        self.queue_draw();
        if let Some(callback) = self.imp().on_select.borrow().as_ref() {
            callback();
        }
    }

    /// Selects on behalf of the user.
    fn pick(&self, path: PathBuf) {
        self.select(Some(path));
        if let Some(callback) = self.imp().on_pick.borrow().as_ref() {
            callback();
        }
    }

    /// Selects the item under a point on behalf of the user; false when there is none.
    pub fn pick_at(&self, x: f64, y: f64) -> bool {
        let path = {
            let cells = self.imp().cells.borrow();
            cell_at(&cells, x as f32, y as f32).and_then(|index| cell_path(&cells, index))
        };
        let found = path.is_some();
        if let Some(path) = path {
            self.pick(path);
        }
        found
    }

    /// The middle of the selected item.
    pub fn selected_point(&self) -> Option<(f64, f64)> {
        let cells = self.imp().cells.borrow();
        let rect = &cells[self.selected_index(&cells)?].rect;
        Some((f64::from(rect.x + rect.width / 2.0), f64::from(rect.y + rect.height / 2.0)))
    }

    pub fn step(&self, step: Step) {
        let next = {
            let cells = self.imp().cells.borrow();
            let allowed = |index: &usize| cells[*index].kind != NodeKind::Rest;
            match self.selected_index(&cells) {
                None => (0..cells.len()).find(allowed),
                Some(current) => {
                    let parent = cells[current].parent;
                    let sibling = |index: &usize| cells[*index].parent == parent && allowed(index);
                    match step {
                        Step::Out => parent,
                        Step::In => (current + 1..cells.len()).find(|index| cells[*index].parent == Some(current) && allowed(index)),
                        Step::Larger => (0..current).rev().find(sibling),
                        Step::Smaller => (current + 1..cells.len()).find(sibling),
                    }
                }
            }
            .and_then(|index| cell_path(&cells, index))
        };
        if let Some(path) = next {
            self.pick(path);
        }
    }

    fn text(&self, text: &str, width: f32) -> pango::Layout {
        let layout = self.create_pango_layout(Some(text));
        layout.set_single_paragraph_mode(true);
        layout.set_ellipsize(pango::EllipsizeMode::End);
        layout.set_width((width.max(0.0) * pango::SCALE as f32) as i32);
        layout
    }

    /// Divides the area again and prepares the drawing.
    pub fn refresh(&self) {
        let imp = self.imp();
        let (width, height) = (self.width() as f32, self.height() as f32);
        let line = self.text("Žg", 100.0).pixel_size().1 as f32;
        let legend = if height > line * 6.0 { line + 6.0 } else { 0.0 };
        let metrics = Metrics {
            min_side: 3.0,
            border: 2.0,
            header: line + 2.0,
            header_min_width: line * 2.5,
            header_min_height: line * 2.0 + 4.0,
        };
        let area = Rect {
            x: 0.0,
            y: 0.0,
            width,
            height: (height - legend).max(0.0),
        };
        let (cells, categories) = {
            let tree = imp.tree.borrow();
            match tree.find(&imp.shown.borrow()) {
                Some(node) => (layout(node, area, &metrics), node.categories()),
                None => (Vec::new(), [0; Category::COUNT]),
            }
        };

        // The nearest directory that still exists replaces a deleted selection. Without any
        // the selection waits, as the tree may be incomplete yet.
        let previous = imp.selected.borrow().clone();
        if let Some(previous) = &previous {
            let kept = previous
                .ancestors()
                .filter(|path| !path.as_os_str().is_empty())
                .find(|path| (0..cells.len()).any(|index| cell_path(&cells, index).as_deref() == Some(*path)))
                .map(Path::to_path_buf);
            if kept.is_some() {
                *imp.selected.borrow_mut() = kept;
            }
        }
        imp.hovered.set(None);

        let snapshot = gtk::Snapshot::new();
        for cell in &cells {
            self.draw_cell(&snapshot, cell, line);
        }
        if legend > 0.0 {
            self.draw_legend(&snapshot, &categories, Rect { y: height - legend, height: legend, ..area }, line);
        }
        *imp.drawing.borrow_mut() = if cells.is_empty() { None } else { snapshot.to_node() };
        *imp.cells.borrow_mut() = cells;
        self.queue_draw();
        if imp.selected.borrow().is_some() || previous.is_some() {
            // Later, because the widgets may be just being laid out.
            let weak = self.downgrade();
            glib::idle_add_local_once(move || {
                if let Some(map) = weak.upgrade() {
                    if let Some(callback) = map.imp().on_select.borrow().as_ref() {
                        callback();
                    }
                }
            });
        }
    }

    fn draw_text(&self, snapshot: &gtk::Snapshot, text: &str, x: f32, y: f32, width: f32, color: &gdk::RGBA) {
        snapshot.save();
        snapshot.translate(&graphene::Point::new(x, y));
        snapshot.append_layout(&self.text(text, width), color);
        snapshot.restore();
    }

    fn draw_cell(&self, snapshot: &gtk::Snapshot, cell: &Cell, line: f32) {
        let rect = &cell.rect;
        let text_width = rect.width - 2.0 * PADDING;
        let mut text = self.color();
        match cell.kind {
            NodeKind::Directory => {
                // Two opaque shades alternate, so nested directories can be told apart and
                // their names stay readable at any depth, in light and dark themes.
                let light_theme = text.red() + text.green() + text.blue() < 1.5;
                let shade = match (light_theme, cell.depth % 2 == 0) {
                    (true, true) => 0.84,
                    (true, false) => 0.74,
                    (false, true) => 0.27,
                    (false, false) => 0.36,
                };
                snapshot.append_color(&gdk::RGBA::new(shade, shade, shade, 1.0), &bounds(rect));
                if cell.header > 0.0 {
                    let label = format!("{}  {}", title(cell), format_bytes(cell.size));
                    self.draw_text(snapshot, &label, rect.x + PADDING, rect.y + 1.0, text_width, &self.color());
                }
                return;
            }
            NodeKind::File(category) => {
                let color = category_color(category);
                let mut edge = color;
                edge.set_red(color.red() * 0.72);
                edge.set_green(color.green() * 0.72);
                edge.set_blue(color.blue() * 0.72);
                snapshot.append_color(&edge, &bounds(rect));
                let inside = graphene::Rect::new(rect.x, rect.y, rect.width - 1.0, rect.height - 1.0);
                snapshot.append_color(&color, &inside);
            }
            NodeKind::Rest => {
                text.set_alpha(0.5);
                snapshot.append_color(&text, &bounds(rect));
            }
        }
        if text_width >= line * 1.8 && rect.height >= line + 2.0 {
            self.draw_text(snapshot, &title(cell), rect.x + PADDING, rect.y + 1.0, text_width, &TEXT);
            if rect.height >= 2.0 * line + 4.0 {
                let size = format_bytes(cell.size);
                self.draw_text(snapshot, &size, rect.x + PADDING, rect.y + line + 1.0, text_width, &TEXT);
            }
        }
    }

    /// Categories present in the directory, the largest first, as far as they fit.
    fn draw_legend(&self, snapshot: &gtk::Snapshot, sizes: &[u64; Category::COUNT], area: Rect, line: f32) {
        let mut present: Vec<_> = Category::ALL.into_iter().filter(|category| sizes[*category as usize] > 0).collect();
        present.sort_by_key(|category| std::cmp::Reverse(sizes[*category as usize]));
        let square = (line * 0.65).round();
        let mut x = area.x + PADDING;
        for category in present {
            let label = format!("{} {}", category.label(), format_bytes(sizes[category as usize]));
            let layout = self.create_pango_layout(Some(&label));
            let width = layout.pixel_size().0 as f32;
            if x + square + PADDING + width > area.x + area.width {
                break;
            }
            let top = area.y + ((area.height - square) / 2.0).round();
            snapshot.append_color(&category_color(category), &graphene::Rect::new(x, top, square, square));
            snapshot.save();
            snapshot.translate(&graphene::Point::new(x + square + PADDING, area.y + (area.height - line) / 2.0));
            snapshot.append_layout(&layout, &self.color());
            snapshot.restore();
            x += square + PADDING + width + 3.0 * PADDING;
        }
    }

    fn draw(&self, snapshot: &gtk::Snapshot) {
        let imp = self.imp();
        let Some(drawing) = imp.drawing.borrow().clone() else {
            let layout = self.create_pango_layout(Some(&imp.placeholder.borrow()));
            let (width, height) = layout.pixel_size();
            snapshot.translate(&graphene::Point::new(
                ((self.width() - width) / 2).max(0) as f32,
                ((self.height() - height) / 2).max(0) as f32,
            ));
            snapshot.append_layout(&layout, &self.color());
            return;
        };
        snapshot.append_node(&drawing);
        let cells = imp.cells.borrow();
        if let Some(cell) = imp.hovered.get().and_then(|index| cells.get(index)) {
            snapshot.append_color(&gdk::RGBA::new(1.0, 1.0, 1.0, 0.25), &bounds(&cell.rect));
        }
        if let Some(index) = self.selected_index(&cells) {
            // Two frames, so that the selection is visible on any colour.
            let rect = bounds(&cells[index].rect);
            // A tiny item gets a larger frame, or it could not be found in the map.
            let grow = |side: f32| ((MIN_FRAME - side) / 2.0).max(0.0);
            let rect = rect.inset_r(-grow(rect.width()), -grow(rect.height()));
            let strong = if self.has_focus() { 1.0 } else { 0.8 };
            let frame = |inset: f32, width: f32, color: gdk::RGBA| {
                let outline = gsk::RoundedRect::from_rect(rect.inset_r(inset, inset), 0.0);
                snapshot.append_border(&outline, &[width; 4], &[color; 4]);
            };
            frame(0.0, 3.0, gdk::RGBA::new(0.88, 0.07, 0.13, strong));
            frame(3.0, 1.0, gdk::RGBA::new(1.0, 1.0, 1.0, strong));
        }
    }
}
