//! Widget with the tree of directories (see `tree.rs`) and the files of the selected one below.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use gtk::glib::{self, BoxedAnyObject};
use gtk::prelude::*;
use gtk::{cairo, gdk, gio, pango};

use crate::model::{format_bytes, quick_match};
use crate::tree::{printable, Row, Tree};

/// Width of one level.
const STEP: f64 = 16.0;
/// Levels with the full width. The deeper ones are narrower and from some depth on they do not
/// move at all, so that there is always a place for the name.
const WIDE_LEVELS: u32 = 5;
const NARROW_STEP: f64 = 6.0;
const NARROW_LEVELS: u32 = 10;
const BAR_WIDTH: i32 = 48;
/// Share of the height that the tree takes at first.
const TREE_SHARE: f64 = 0.64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TreeStep {
    /// Expands the directory, or goes to the first one in it.
    In,
    /// Collapses the directory, or goes to the one it is in.
    Out,
    Toggle,
    Expand,
    /// On the root it leaves only the first level.
    Collapse,
    ExpandAll,
}

/// What the keyboard is at; the path is relative to the root of the tree.
pub struct Selected {
    pub path: PathBuf,
    pub is_dir: bool,
    pub is_link: bool,
    pub size: u64,
}

struct Shown {
    tree: Tree,
    /// Path of the root.
    root: PathBuf,
    expanded: Vec<bool>,
}

/// A name is being typed and the first item with it is selected.
struct Search {
    typed: String,
    in_files: bool,
    /// Where it began: the directory, or the position of the file.
    start: usize,
    /// What was expanded then. Directories expanded on the way to one found are collapsed again
    /// when the search goes elsewhere.
    expanded: Vec<bool>,
    /// Directories with the name, or positions of files. A directory may be joined with others
    /// in its line.
    found: Vec<usize>,
    /// Which of them is selected.
    at: usize,
}

type Callback = RefCell<Option<Rc<dyn Fn()>>>;

pub struct Inner {
    paned: gtk::Paned,
    rows: gio::ListStore,
    selection: gtk::SingleSelection,
    list: gtk::ListView,
    path: gtk::Label,
    totals: gtk::Label,
    files: gio::ListStore,
    files_selection: gtk::SingleSelection,
    files_list: gtk::ListView,
    files_stack: gtk::Stack,
    no_files: gtk::Label,
    shown: RefCell<Option<Shown>>,
    /// Lines and marks of the visible rows by directory.
    branches: RefCell<HashMap<usize, gtk::DrawingArea>>,
    /// The keyboard is, or was last, in the files.
    in_files: Cell<bool>,
    /// Relative path to select in the next tree that has it, after a rename.
    awaited: RefCell<Option<PathBuf>>,
    search: RefCell<Option<Search>>,
    /// The rows are being replaced.
    changing: Cell<bool>,
    on_select: Callback,
    on_open: Callback,
}

#[derive(Clone)]
pub struct FolderTree(Rc<Inner>);

/// Left edge of a level; the root has level 0.
fn level_x(level: u32) -> f64 {
    let wide = level.min(WIDE_LEVELS);
    let narrow = (level - wide).min(NARROW_LEVELS);
    f64::from(wide) * STEP + f64::from(narrow) * NARROW_STEP
}

/// Lines and the mark take this much before the icon.
fn branch_width(depth: u32) -> f64 {
    if depth == 0 { 0.0 } else { level_x(depth - 1) + STEP }
}

fn draw_branch(area: &gtk::DrawingArea, context: &cairo::Context, height: f64, row: &Row, mark: Option<bool>) {
    let color = area.color();
    let set_color = |alpha: f32| {
        let (red, green, blue) = (color.red().into(), color.green().into(), color.blue().into());
        context.set_source_rgba(red, green, blue, (color.alpha() * alpha).into());
    };
    let center = |level: u32| level_x(level) + (STEP / 2.0).floor() + 0.5;
    let middle = (height / 2.0).floor() + 0.5;
    context.set_line_width(1.0);
    set_color(0.35);
    let mut last_x = f64::INFINITY;
    // From the deepest one; levels at the same place are drawn once.
    for level in (0..row.depth).rev().take(64) {
        let up = row.depth - 1 - level;
        let x = center(level);
        if x == last_x {
            continue;
        }
        last_x = x;
        if up == 0 {
            context.move_to(x, 0.0);
            context.line_to(x, if row.lines & 1 == 1 { height } else { middle });
            context.move_to(x, middle);
            context.line_to(branch_width(row.depth), middle);
        } else if row.lines >> up & 1 == 1 {
            context.move_to(x, 0.0);
            context.line_to(x, height);
        }
    }
    let _ = context.stroke();

    let Some(expanded) = mark else { return };
    let x = center(row.depth - 1);
    let half = 4.0;
    // The line must not go through the mark.
    context.rectangle(x - half - 0.5, middle - half - 0.5, 2.0 * half + 1.0, 2.0 * half + 1.0);
    context.set_operator(cairo::Operator::Clear);
    let _ = context.fill();
    context.set_operator(cairo::Operator::Over);
    set_color(0.55);
    context.rectangle(x - half, middle - half, 2.0 * half, 2.0 * half);
    let _ = context.stroke();
    set_color(1.0);
    context.move_to(x - 2.5, middle);
    context.line_to(x + 2.5, middle);
    if !expanded {
        context.move_to(x, middle - 2.5);
        context.line_to(x, middle + 2.5);
    }
    let _ = context.stroke();
}

fn draw_bar(area: &gtk::DrawingArea, context: &cairo::Context, width: f64, height: f64, share: f64) {
    let color = area.color();
    let (red, green, blue) = (color.red().into(), color.green().into(), color.blue().into());
    let thickness = 5.0;
    let top = ((height - thickness) / 2.0).floor();
    context.set_source_rgba(red, green, blue, 0.2);
    context.rectangle(0.0, top, width, thickness);
    let _ = context.fill();
    context.set_source_rgba(red, green, blue, 0.9);
    let filled = if share > 0.0 { (share * width).max(1.0) } else { 0.0 };
    context.rectangle(0.0, top, filled, thickness);
    let _ = context.fill();
}

fn label(css_class: &str) -> gtk::Label {
    let label = gtk::Label::new(None);
    label.set_xalign(0.0);
    label.add_css_class(css_class);
    label
}

/// Children of a row in their order.
fn child<T: IsA<gtk::Widget>>(parent: &impl IsA<gtk::Widget>, index: usize) -> T {
    let mut child = parent.first_child();
    for _ in 0..index {
        child = child.and_then(|child| child.next_sibling());
    }
    child.and_downcast().expect("part of the row")
}

fn scrolled(list: &gtk::ListView) -> gtk::ScrolledWindow {
    let scroll = gtk::ScrolledWindow::new();
    scroll.set_child(Some(list));
    scroll.set_vexpand(true);
    scroll
}

impl FolderTree {
    pub fn new() -> FolderTree {
        let rows = gio::ListStore::new::<BoxedAnyObject>();
        let selection = gtk::SingleSelection::new(Some(rows.clone()));
        let list = gtk::ListView::new(Some(selection.clone()), None::<gtk::ListItemFactory>);
        list.add_css_class("folder-tree");

        let files = gio::ListStore::new::<BoxedAnyObject>();
        let files_selection = gtk::SingleSelection::new(None::<gio::ListModel>);
        files_selection.set_autoselect(false);
        files_selection.set_can_unselect(true);
        files_selection.set_model(Some(&files));
        let files_list = gtk::ListView::new(Some(files_selection.clone()), Some(file_factory()));
        files_list.add_css_class("folder-tree");

        let path = label("folder-tree-path");
        path.set_hexpand(true);
        // The end says the most.
        path.set_ellipsize(pango::EllipsizeMode::Start);
        let totals = label("dim-label");
        let heading = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        heading.add_css_class("folder-tree-heading");
        heading.append(&path);
        heading.append(&totals);

        let no_files = gtk::Label::new(None);
        no_files.add_css_class("dim-label");
        no_files.set_wrap(true);
        no_files.set_justify(gtk::Justification::Center);
        let files_stack = gtk::Stack::new();
        files_stack.add_child(&no_files);
        files_stack.add_child(&scrolled(&files_list));
        files_stack.set_vexpand(true);
        files_stack.add_css_class("folder-tree-files");
        let bottom = gtk::Box::new(gtk::Orientation::Vertical, 0);
        bottom.append(&heading);
        bottom.append(&files_stack);

        let paned = gtk::Paned::new(gtk::Orientation::Vertical);
        paned.set_start_child(Some(&scrolled(&list)));
        paned.set_end_child(Some(&bottom));
        paned.set_shrink_start_child(false);
        paned.set_shrink_end_child(false);

        let tree = FolderTree(Rc::new(Inner {
            paned,
            rows,
            selection,
            list,
            path,
            totals,
            files,
            files_selection,
            files_list,
            files_stack,
            no_files,
            shown: RefCell::default(),
            branches: RefCell::default(),
            in_files: Cell::default(),
            awaited: RefCell::default(),
            search: RefCell::default(),
            changing: Cell::default(),
            on_select: RefCell::default(),
            on_open: RefCell::default(),
        }));
        tree.setup();
        tree
    }

    pub fn widget(&self) -> &gtk::Widget {
        self.0.paned.upcast_ref()
    }

    fn setup(&self) {
        let inner = &self.0;
        inner.list.set_factory(Some(&self.folder_factory()));

        let placed = Cell::new(false);
        inner.paned.connect_max_position_notify(move |paned| {
            // The height is known only now; later the user decides.
            if paned.max_position() > 100 && !placed.replace(true) {
                paned.set_position((f64::from(paned.max_position()) * TREE_SHARE) as i32);
            }
        });

        let weak = Rc::downgrade(inner);
        inner.selection.connect_selected_notify(move |_| {
            if let Some(tree) = upgrade(&weak).filter(|tree| !tree.0.changing.get()) {
                tree.0.awaited.take();
                tree.0.search.take();
                tree.show_files(None);
                tree.notify_select();
            }
        });
        let weak = Rc::downgrade(inner);
        inner.files_selection.connect_selected_notify(move |_| {
            if let Some(tree) = upgrade(&weak).filter(|tree| !tree.0.changing.get()) {
                tree.0.awaited.take();
                tree.0.search.take();
                tree.notify_select();
            }
        });
        for (list, in_files) in [(&inner.list, false), (&inner.files_list, true)] {
            let focus = gtk::EventControllerFocus::new();
            let weak = Rc::downgrade(inner);
            focus.connect_enter(move |_| {
                if let Some(tree) = upgrade(&weak) {
                    if tree.0.in_files.replace(in_files) != in_files {
                        tree.0.search.take();
                    }
                    tree.notify_select();
                }
            });
            list.add_controller(focus);
            let weak = Rc::downgrade(inner);
            list.connect_activate(move |_, _| {
                if let Some(tree) = upgrade(&weak) {
                    tree.0.in_files.set(in_files);
                    call(&tree.0.on_open);
                }
            });
        }
    }

    fn folder_factory(&self) -> gtk::SignalListItemFactory {
        let factory = gtk::SignalListItemFactory::new();
        let icon = gio::content_type_get_icon("inode/directory");
        let weak = Rc::downgrade(&self.0);
        factory.connect_setup(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().expect("list item");
            let branch = gtk::DrawingArea::new();
            let image = gtk::Image::from_gicon(&icon);
            let name = label("folder-tree-name");
            name.set_ellipsize(pango::EllipsizeMode::Middle);
            // Otherwise a very narrow panel would leave nothing of it.
            name.set_width_chars(6);
            name.set_hexpand(true);
            let bar = gtk::DrawingArea::new();
            bar.set_content_width(BAR_WIDTH);
            bar.add_css_class("folder-tree-bar");
            let size = label("folder-tree-size");
            size.set_xalign(1.0);
            size.set_width_chars(10);
            let line = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            line.append(&branch);
            line.append(&image);
            line.append(&name);
            line.append(&bar);
            line.append(&size);
            item.set_child(Some(&line));

            // Only the mark expands and collapses; elsewhere a click selects the directory.
            let click = gtk::GestureClick::new();
            let (weak, weak_item) = (weak.clone(), item.downgrade());
            click.connect_pressed(move |click, _, x, _| {
                let (Some(tree), Some(item)) = (upgrade(&weak), weak_item.upgrade()) else { return };
                let Some(row) = item.item().map(|item| row_of(&item)) else { return };
                if x >= branch_width(row.depth) - STEP && tree.can_toggle(&row) {
                    click.set_state(gtk::EventSequenceState::Claimed);
                    tree.toggle(item.position());
                }
            });
            branch.add_controller(click);
        });

        let weak = Rc::downgrade(&self.0);
        factory.connect_bind(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().expect("list item");
            let (Some(tree), Some(line), Some(row)) = (upgrade(&weak), item.child(), item.item()) else { return };
            tree.bind(&line, row_of(&row));
        });
        let weak = Rc::downgrade(&self.0);
        factory.connect_unbind(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().expect("list item");
            let (Some(tree), Some(line), Some(row)) = (upgrade(&weak), item.child(), item.item()) else { return };
            let area: gtk::DrawingArea = child(&line, 0);
            let mut branches = tree.0.branches.borrow_mut();
            // Another row may already be bound to the same directory.
            if branches.get(&row_of(&row).folder) == Some(&area) {
                branches.remove(&row_of(&row).folder);
            }
        });
        factory
    }

    fn bind(&self, line: &gtk::Widget, row: Row) {
        let shown = self.0.shown.borrow();
        let Some(Shown { tree, root, .. }) = shown.as_ref().filter(|shown| shown.tree.contains(row.folder)) else { return };
        let folder = tree.folder(row.folder);

        let branch: gtk::DrawingArea = child(line, 0);
        branch.set_content_width(branch_width(row.depth) as i32);
        let weak = Rc::downgrade(&self.0);
        branch.set_draw_func(move |area, context, _, height| {
            let Some(tree) = upgrade(&weak) else { return };
            let mark = tree.can_toggle(&row).then(|| tree.is_expanded(row.folder));
            draw_branch(area, context, height.into(), &row, mark);
        });
        self.0.branches.borrow_mut().insert(row.folder, branch);

        let name: gtk::Label = child(line, 2);
        let (above, own) = if row.folder == 0 {
            (String::new(), root_name(root))
        } else {
            tree.names(&row)
        };
        let escape = |text: &str| glib::markup_escape_text(text).to_string();
        let mut markup = String::new();
        if !above.is_empty() {
            markup.push_str(&format!("<span alpha=\"60%\">{}</span>", escape(&above)));
        }
        markup.push_str(&escape(&own));
        if !folder.note.is_empty() {
            markup.push_str(&format!("  <i><span alpha=\"60%\">{}</span></i>", folder.note));
        }
        name.set_markup(&markup);
        // Of joined names the last one is the directory that is selected.
        name.set_ellipsize(if above.is_empty() { pango::EllipsizeMode::Middle } else { pango::EllipsizeMode::Start });
        let tip = printable(tree.path(row.folder).as_os_str());
        name.set_tooltip_text((!tip.is_empty()).then_some(tip.as_str()));

        let bar: gtk::DrawingArea = child(line, 3);
        let total = tree.folder(0).size;
        let share = if total == 0 { 0.0 } else { folder.size as f64 / total as f64 };
        bar.set_draw_func(move |area, context, width, height| draw_bar(area, context, width.into(), height.into(), share));
        let size: gtk::Label = child(line, 4);
        size.set_text(&tree.size_text(row.folder));
    }

    /// Called when something else is selected or the keyboard goes between the tree and files.
    pub fn connect_select(&self, callback: impl Fn() + 'static) {
        *self.0.on_select.borrow_mut() = Some(Rc::new(callback));
    }

    /// Called on Enter and a double click.
    pub fn connect_open(&self, callback: impl Fn() + 'static) {
        *self.0.on_open.borrow_mut() = Some(Rc::new(callback));
    }

    fn notify_select(&self) {
        call(&self.0.on_select);
    }

    /// Path of the shown tree.
    pub fn root(&self) -> Option<PathBuf> {
        self.0.shown.borrow().as_ref().map(|shown| shown.root.clone())
    }

    pub fn in_archive(&self) -> bool {
        self.0.shown.borrow().as_ref().is_some_and(|shown| shown.tree.in_archive)
    }

    pub fn is_unfinished(&self) -> bool {
        self.0.shown.borrow().as_ref().is_some_and(|shown| shown.tree.unfinished)
    }

    pub fn clear(&self) {
        let inner = &self.0;
        if inner.shown.borrow().is_none() {
            return;
        }
        inner.changing.set(true);
        inner.rows.remove_all();
        inner.files.remove_all();
        inner.shown.take();
        inner.in_files.set(false);
        inner.awaited.take();
        inner.search.take();
        inner.changing.set(false);
    }

    /// An item of the tree has a new path; it is selected once the tree is read again.
    pub fn await_item(&self, path: &Path) {
        if let Some(relative) = self.root().and_then(|root| path.strip_prefix(root).ok().map(Path::to_path_buf)) {
            *self.0.awaited.borrow_mut() = Some(relative).filter(|relative| !relative.as_os_str().is_empty());
        }
    }

    /// Shows a tree. When it is the last one read again, everything stays where it was.
    pub fn set_tree(&self, tree: Tree, root: PathBuf) {
        let inner = &self.0;
        let old = inner.shown.take().filter(|old| old.root == root);
        let old_folder = self.selected_row().filter(|_| old.is_some()).map_or(0, |row| row.folder);
        let old_file = inner.files_selection.selected();
        let (expanded, mut selected) = match &old {
            Some(old) => (tree.open_like(&old.tree, &old.expanded), tree.nearest(&old.tree.path(old_folder))),
            None => (tree.open(), 0),
        };
        let mut search = inner.search.take().filter(|_| old.is_some());
        if let (Some(search), Some(old)) = (&mut search, &old) {
            search.expanded = tree.open_like(&old.tree, &search.expanded);
            search.start = if search.in_files {
                tree.file_again(selected, &old.tree, old_folder, search.start).unwrap_or(0)
            } else {
                // Its line may have been divided, and then the one with the name is selected.
                match search.found.get(search.at).and_then(|found| tree.find(&old.tree.path(*found))) {
                    Some((found, None)) => {
                        selected = tree.joined(found);
                        (search.found, search.at) = (vec![found], 0);
                    }
                    _ => search.found.clear(),
                }
                tree.nearest(&old.tree.path(search.start))
            };
        }
        let mut file = old.as_ref().and_then(|old| tree.file_again(selected, &old.tree, old_folder, old_file as usize));
        // When it is not there, this tree was read before the rename and the next one will have it.
        let mut awaited = inner.awaited.take().filter(|_| old.is_some());
        if let Some((folder, found)) = awaited.as_ref().and_then(|path| tree.find(path)) {
            (selected, file) = (folder, found);
            awaited = None;
        }
        if old.is_none() {
            inner.in_files.set(false);
        }
        let mut rows = vec![Row::ROOT];
        rows.extend(tree.rows(Row::ROOT, &expanded));
        *inner.shown.borrow_mut() = Some(Shown { tree, root, expanded });

        let had_focus = inner.paned.focus_child().is_some();
        let place = old.is_some().then(|| inner.list.vadjustment().map(|adjustment| adjustment.value())).flatten();
        inner.changing.set(true);
        inner.rows.splice(0, inner.rows.n_items(), &objects(&rows));
        inner.changing.set(false);
        self.select(selected, had_focus && !inner.in_files.get());
        match place {
            Some(place) => {
                if let Some(adjustment) = inner.list.vadjustment() {
                    adjustment.set_value(place);
                }
            }
            None => inner.list.scroll_to(0, gtk::ListScrollFlags::empty(), None),
        }
        // A directory may be joined with the only one left in it, which has other files.
        let file = file.filter(|_| self.selected_row().is_some_and(|row| row.folder == selected));
        self.show_files(file.map(|file| file as u32));
        // Otherwise the keyboard would come to a file the user has not chosen.
        if file.is_none() && old_file != gtk::INVALID_LIST_POSITION && inner.in_files.replace(false) && had_focus {
            self.focus();
        }
        if had_focus && inner.in_files.get() {
            self.focus();
        }
        *inner.awaited.borrow_mut() = awaited;
        if let Some(search) = search.filter(|search| !search.found.is_empty()) {
            self.search_again(search);
        }
        self.notify_select();
    }

    fn row(&self, position: u32) -> Option<Row> {
        self.0.rows.item(position).map(|item| row_of(&item))
    }

    fn selected_row(&self) -> Option<Row> {
        self.0.selection.selected_item().map(|item| row_of(&item))
    }

    fn is_expanded(&self, folder: usize) -> bool {
        self.0.shown.borrow().as_ref().and_then(|shown| shown.expanded.get(folder).copied()).unwrap_or_default()
    }

    /// The root is always expanded.
    fn can_toggle(&self, row: &Row) -> bool {
        let shown = self.0.shown.borrow();
        row.depth > 0 && shown.as_ref().is_some_and(|shown| shown.tree.contains(row.folder) && shown.tree.has_children(row.folder))
    }

    fn move_to(&self, position: u32, focus: bool) {
        let flags = if focus {
            gtk::ListScrollFlags::SELECT | gtk::ListScrollFlags::FOCUS
        } else {
            gtk::ListScrollFlags::SELECT
        };
        self.0.list.scroll_to(position, flags, None);
    }

    /// Selects the directory, or the one above it that is visible.
    fn select(&self, folder: usize, focus: bool) {
        let position = {
            let mut shown = self.0.shown.borrow_mut();
            let Some(shown) = shown.as_mut() else { return };
            let folder = shown.tree.joined(folder);
            let is_visible = |folder| (0..self.0.rows.n_items()).find(|position| self.row(*position).is_some_and(|row| row.folder == folder));
            let mut way = shown.tree.path(folder);
            loop {
                if let Some(position) = is_visible(shown.tree.nearest(&way)) {
                    break position;
                }
                if !way.pop() {
                    break 0;
                }
            }
        };
        self.move_to(position, focus);
    }

    fn toggle(&self, position: u32) {
        let Some(row) = self.row(position) else { return };
        self.set_expanded(position, !self.is_expanded(row.folder), false);
    }

    /// Expands or collapses a row, with `all` also everything in it.
    fn set_expanded(&self, position: u32, expand: bool, all: bool) {
        let inner = &self.0;
        self.search_end();
        let Some(row) = self.row(position) else { return };
        let below = (position + 1..inner.rows.n_items())
            .take_while(|below| self.row(*below).is_some_and(|below| below.depth > row.depth))
            .count() as u32;
        let rows = {
            let mut shown = inner.shown.borrow_mut();
            let Some(Shown { tree, expanded, .. }) = shown.as_mut() else { return };
            if all {
                tree.set_all(row.folder, expanded, expand);
            }
            expanded[row.folder] = expand || row.depth == 0;
            tree.rows(row, expanded)
        };
        // The keyboard would be lost with the row it is on.
        let selected = inner.selection.selected();
        if selected > position && selected <= position + below {
            self.move_to(position, inner.list.focus_child().is_some());
        }
        inner.rows.splice(position + 1, below, &objects(&rows));
        if let Some(branch) = inner.branches.borrow().get(&row.folder) {
            branch.queue_draw();
        }
    }

    pub fn step(&self, step: TreeStep) {
        let position = self.0.selection.selected();
        let Some(row) = self.row(position) else { return };
        let is_expanded = self.is_expanded(row.folder);
        match step {
            TreeStep::In if !self.can_toggle(&row) && row.depth > 0 => {}
            TreeStep::In if is_expanded => {
                if self.row(position + 1).is_some_and(|below| below.depth > row.depth) {
                    self.move_to(position + 1, true);
                }
            }
            TreeStep::In => self.set_expanded(position, true, false),
            TreeStep::Out if is_expanded && self.can_toggle(&row) => self.set_expanded(position, false, false),
            TreeStep::Out => {
                let above = (0..position).rev().find(|above| self.row(*above).is_some_and(|above| above.depth < row.depth));
                if let Some(above) = above {
                    self.move_to(above, true);
                }
            }
            TreeStep::Toggle if self.can_toggle(&row) => self.toggle(position),
            TreeStep::Toggle => {}
            TreeStep::Expand => self.set_expanded(position, true, false),
            TreeStep::Collapse => self.set_expanded(position, false, row.depth == 0),
            TreeStep::ExpandAll => self.set_expanded(position, true, true),
        }
    }

    /// Like a click on the mark.
    #[cfg(test)]
    pub fn toggle_selected(&self) {
        self.toggle(self.0.selection.selected());
    }

    #[cfg(test)]
    pub fn shown_rows(&self) -> u32 {
        self.0.rows.n_items()
    }

    // ---- Search by typing a name, like in the list ----

    pub fn search_active(&self) -> bool {
        self.0.search.borrow().is_some()
    }

    /// For the user, with markup.
    pub fn search_text(&self) -> Option<String> {
        let search = self.0.search.borrow();
        let Search { typed, in_files, found, at, .. } = search.as_ref()?;
        let what = if *in_files { "souboru" } else { "složky" };
        let more = if found.len() > 1 { format!("   {}. z {} (↑/↓)", at + 1, found.len()) } else { String::new() };
        Some(format!("Hledání {what}: <b>{}</b>{more}", glib::markup_escape_text(typed)))
    }

    /// Adds a character, unless there would be nothing with such a name.
    pub fn search_push(&self, typed: char) {
        let inner = &self.0;
        let in_files = inner.in_files.get();
        let mut search = inner.search.take().unwrap_or_else(|| Search {
            typed: String::new(),
            in_files,
            start: match inner.files_selection.selected() {
                _ if !in_files => self.selected_row().map_or(0, |row| row.folder),
                gtk::INVALID_LIST_POSITION => 0,
                position => position as usize,
            },
            expanded: inner.shown.borrow().as_ref().map(|shown| shown.expanded.clone()).unwrap_or_default(),
            found: Vec::new(),
            at: 0,
        });
        search.typed.push(typed);
        let (found, at) = self.find(&search);
        if found.is_empty() {
            inner.paned.error_bell();
            search.typed.pop();
            if !search.typed.is_empty() {
                *inner.search.borrow_mut() = Some(search);
            }
            return;
        }
        self.go_to_found(Search { found, at, ..search });
    }

    /// Takes the last character back; without the first one everything is as it was before.
    pub fn search_pop(&self) {
        let Some(mut search) = self.0.search.take() else { return };
        search.typed.pop();
        let (found, at) = if search.typed.is_empty() { (vec![search.start], 0) } else { self.find(&search) };
        let is_over = search.typed.is_empty();
        self.go_to_found(Search { found, at, ..search });
        if is_over {
            self.search_end();
        }
    }

    /// Goes to another one with the name, after the last one to the first.
    pub fn search_next(&self, forward: bool) {
        let Some(search) = self.0.search.take() else { return };
        let count = search.found.len();
        let at = (search.at + if forward { 1 } else { count - 1 }) % count;
        self.go_to_found(Search { at, ..search });
    }

    pub fn search_end(&self) {
        if self.0.search.take().is_some() {
            self.notify_select();
        }
    }

    fn find(&self, search: &Search) -> (Vec<usize>, usize) {
        let shown = self.0.shown.borrow();
        let (Some(Shown { tree, .. }), Some(row)) = (shown.as_ref(), self.selected_row()) else { return Default::default() };
        if !search.in_files {
            return tree.search(&search.typed, search.start);
        }
        let is_match = quick_match(&search.typed);
        let files = tree.folder(row.folder).files.iter().enumerate();
        let found: Vec<usize> =
            files.filter(|(_, file)| is_match(&file.name.to_string_lossy().to_lowercase())).map(|(index, _)| index).collect();
        let at = found.iter().position(|index| *index >= search.start).unwrap_or(0);
        (found, at)
    }

    /// The tree was read again, and what is selected stays.
    fn search_again(&self, search: Search) {
        let selected = if search.in_files {
            Some(self.0.files_selection.selected() as usize)
        } else {
            self.selected_row().map(|row| row.folder)
        };
        let (mut found, _) = self.find(&search);
        let is_selected = |found: usize| match self.0.shown.borrow().as_ref() {
            Some(shown) if !search.in_files => Some(shown.tree.joined(found)) == selected,
            _ => Some(found) == selected,
        };
        if let Some(at) = found.iter().position(|found| is_selected(*found)) {
            // Several directories of one line can have the name, and it may be divided later.
            if !search.in_files {
                found[at] = search.found[search.at];
            }
            *self.0.search.borrow_mut() = Some(Search { found, at, ..search });
        }
    }

    fn go_to_found(&self, search: Search) {
        let inner = &self.0;
        let Some(&found) = search.found.get(search.at) else { return };
        inner.awaited.take();
        // The user has not chosen anything else meanwhile.
        inner.changing.set(true);
        if search.in_files {
            let flags = gtk::ListScrollFlags::SELECT | gtk::ListScrollFlags::FOCUS;
            inner.files_list.scroll_to(found as u32, flags, None);
        } else {
            let (both, wanted) = {
                let shown = inner.shown.borrow();
                let Some(Shown { tree, expanded, .. }) = shown.as_ref() else { return inner.changing.set(false) };
                let mut wanted = search.expanded.clone();
                tree.reveal(found, &mut wanted);
                (expanded.iter().zip(&wanted).map(|(now, wanted)| *now || *wanted).collect(), wanted)
            };
            // The row with the keyboard must not disappear before the keyboard is elsewhere.
            self.show_expanded(both);
            self.select(found, true);
            self.show_expanded(wanted);
            self.select(found, true);
        }
        inner.changing.set(false);
        if !search.in_files {
            self.show_files(None);
        }
        *inner.search.borrow_mut() = Some(search);
        self.notify_select();
    }

    /// Changes only the rows that differ.
    fn show_expanded(&self, wanted: Vec<bool>) {
        let inner = &self.0;
        let rows = {
            let mut shown = inner.shown.borrow_mut();
            let Some(Shown { tree, expanded, .. }) = shown.as_mut().filter(|shown| shown.expanded != wanted) else { return };
            *expanded = wanted;
            let mut rows = vec![Row::ROOT];
            rows.extend(tree.rows(Row::ROOT, expanded));
            rows
        };
        let count = inner.rows.n_items() as usize;
        let shorter = count.min(rows.len());
        let same = |position: usize, row: &Row| self.row(position as u32).as_ref() == Some(row);
        let start = (0..shorter).take_while(|index| same(*index, &rows[*index])).count();
        let end = (0..shorter - start).take_while(|index| same(count - 1 - index, &rows[rows.len() - 1 - index])).count();
        inner.rows.splice(start as u32, (count - start - end) as u32, &objects(&rows[start..rows.len() - end]));
        for branch in inner.branches.borrow().values() {
            branch.queue_draw();
        }
    }

    /// Lists the files of the selected directory and selects one of them, if any.
    fn show_files(&self, selected: Option<u32>) {
        let inner = &self.0;
        let Some(row) = self.selected_row() else { return };
        let (files, message) = {
            let shown = inner.shown.borrow();
            let Some(Shown { tree, root, .. }) = shown.as_ref() else { return };
            let folder = tree.folder(row.folder);
            let mut path = root_name(root);
            if row.folder != 0 {
                path = format!("{path}/{}", printable(tree.path(row.folder).as_os_str()));
            }
            inner.path.set_text(&path);
            inner.path.set_tooltip_text(Some(&path));
            let own = folder.files.iter().fold(0u64, |size, file| size.saturating_add(file.size));
            inner.totals.set_text(&match folder.files.len() {
                0 => String::new(),
                count => format!("Souborů: {count}, {}", format_bytes(own)),
            });
            let files: Vec<BoxedAnyObject> = folder
                .files
                .iter()
                .map(|file| BoxedAnyObject::new((printable(&file.name), file.size, file.is_link)))
                .collect();
            let message = match folder.note {
                "" if folder.unread => "Ještě nepřečteno".to_owned(),
                "" => "Přímo v této složce nejsou soubory.".to_owned(),
                note => format!("Obsah se nečte: {note}"),
            };
            (files, message)
        };
        let count = files.len() as u32;
        inner.changing.set(true);
        inner.files.splice(0, inner.files.n_items(), &files);
        inner.files_selection.set_selected(selected.unwrap_or(gtk::INVALID_LIST_POSITION));
        inner.changing.set(false);
        if count > 0 {
            inner.files_list.scroll_to(selected.unwrap_or(0), gtk::ListScrollFlags::empty(), None);
        }
        inner.no_files.set_text(&message);
        let page = if count == 0 { inner.files_stack.first_child() } else { inner.files_stack.last_child() };
        inner.files_stack.set_visible_child(&page.expect("page"));
    }

    pub fn is_in_files(&self) -> bool {
        self.0.in_files.get()
    }

    /// Goes to the files, or back to the tree. False when there are no files.
    pub fn go_to_files(&self, files: bool) -> bool {
        if files && self.0.files.n_items() == 0 {
            return false;
        }
        self.search_end();
        self.0.in_files.set(files);
        self.focus();
        true
    }

    /// The lists of the directories and of the files.
    pub fn lists(&self) -> [gtk::ListView; 2] {
        [self.0.list.clone(), self.0.files_list.clone()]
    }

    /// Selects the item under a point of one of the lists; false when there is none.
    pub fn pick_at(&self, list: &gtk::ListView, x: f64, y: f64) -> bool {
        let Some(row) = row_widget_at(list, x, y) else { return false };
        // The row does not tell its position, but it can select itself: (modify, extend).
        row.grab_focus();
        row.activate_action("listitem.select", Some(&(false, false).to_variant())).is_ok()
    }

    pub fn focus(&self) {
        let inner = &self.0;
        if inner.in_files.get() && inner.files.n_items() > 0 {
            let selected = inner.files_selection.selected();
            let position = if selected == gtk::INVALID_LIST_POSITION { 0 } else { selected };
            inner.files_list.grab_focus();
            inner.files_list.scroll_to(position, gtk::ListScrollFlags::SELECT | gtk::ListScrollFlags::FOCUS, None);
        } else {
            inner.list.grab_focus();
            self.move_to(inner.selection.selected(), true);
        }
    }

    pub fn selected(&self) -> Option<Selected> {
        let inner = &self.0;
        let row = self.selected_row()?;
        let shown = inner.shown.borrow();
        let tree = &shown.as_ref()?.tree;
        let folder = tree.folder(row.folder);
        let path = tree.path(row.folder);
        if inner.in_files.get() {
            let file = folder.files.get(inner.files_selection.selected() as usize)?;
            return Some(Selected { path: path.join(&file.name), is_dir: false, is_link: file.is_link, size: file.size });
        }
        Some(Selected { path, is_dir: true, is_link: false, size: folder.size })
    }

    /// Description of what is selected.
    pub fn info(&self) -> String {
        let Some(row) = self.selected_row() else { return String::new() };
        if self.0.in_files.get() {
            return self.selected().map_or(String::new(), |file| {
                let name = file.path.file_name().map(printable).unwrap_or_default();
                format!("{name}   {}", format_bytes(file.size))
            });
        }
        let shown = self.0.shown.borrow();
        let Some(Shown { tree, .. }) = shown.as_ref() else { return String::new() };
        let folder = tree.folder(row.folder);
        let mut text = format!("{}   souborů: {}", tree.size_text(row.folder), folder.count);
        let total = tree.folder(0).size;
        if row.folder != 0 && total > 0 {
            text.push_str(&format!("   {:.1} % celku", folder.size as f64 * 100.0 / total as f64));
        }
        text
    }
}

fn upgrade(weak: &Weak<Inner>) -> Option<FolderTree> {
    weak.upgrade().map(FolderTree)
}

/// The callback may change the tree, so nothing stays borrowed.
fn call(callback: &Callback) {
    let callback = callback.borrow().clone();
    if let Some(callback) = callback {
        callback();
    }
}

fn root_name(root: &Path) -> String {
    printable(root.file_name().unwrap_or(root.as_os_str()))
}

fn row_of(item: &glib::Object) -> Row {
    *item.downcast_ref::<BoxedAnyObject>().expect("row of the tree").borrow::<Row>()
}

fn objects(rows: &[Row]) -> Vec<BoxedAnyObject> {
    rows.iter().copied().map(BoxedAnyObject::new).collect()
}

fn file_factory() -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().expect("list item");
        let name = label("folder-tree-name");
        name.set_ellipsize(pango::EllipsizeMode::Middle);
        name.set_width_chars(6);
        name.set_hexpand(true);
        let size = label("folder-tree-size");
        let line = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        line.append(&gtk::Image::new());
        line.append(&name);
        line.append(&size);
        item.set_child(Some(&line));
    });
    factory.connect_bind(|_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().expect("list item");
        let (Some(line), Some(file)) = (item.child(), item.item().and_downcast::<BoxedAnyObject>()) else { return };
        let file = file.borrow::<(String, u64, bool)>();
        let (name, size, is_link) = &*file;
        let content_type = if *is_link {
            glib::GString::from("inode/symlink")
        } else {
            gio::content_type_guess(Some(name.as_str()), None).0
        };
        child::<gtk::Image>(&line, 0).set_from_gicon(&gio::content_type_get_icon(&content_type));
        child::<gtk::Label>(&line, 1).set_text(name);
        child::<gtk::Label>(&line, 2).set_text(&format_bytes(*size));
    });
    factory
}

/// The row of a list under a point of the list.
pub fn row_widget_at(list: &impl IsA<gtk::Widget>, x: f64, y: f64) -> Option<gtk::Widget> {
    let picked = list.pick(x, y, gtk::PickFlags::DEFAULT)?;
    std::iter::successors(Some(picked), |widget| widget.parent())
        .take_while(|widget| widget != list.upcast_ref())
        .find(|widget| widget.css_name() == "row")
}

/// What a key does in the tree; `None` leaves it to the list.
pub fn step_for_key(key: gdk::Key) -> Option<TreeStep> {
    use gdk::Key;
    Some(match key {
        Key::Right | Key::KP_Right => TreeStep::In,
        Key::Left | Key::KP_Left => TreeStep::Out,
        Key::space => TreeStep::Toggle,
        Key::plus | Key::KP_Add => TreeStep::Expand,
        Key::minus | Key::KP_Subtract => TreeStep::Collapse,
        Key::asterisk | Key::KP_Multiply => TreeStep::ExpandAll,
        _ => return None,
    })
}
