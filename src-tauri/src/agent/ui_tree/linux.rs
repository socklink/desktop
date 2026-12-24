//! AT-SPI: the accessibility tree of Linux desktops, over D-Bus.
//!
//! Every app answers for its own windows, so each call has a short time limit and a whole
//! reading has a deadline: an app that hangs costs a moment, not the connection.

use super::{Element, Failure, OpenWindow, UiTree, Window};
use crate::agent::protocol::Button;
use crate::agent::tools::{apps, input};
use dbus::arg::{AppendAll, ReadAll};
use dbus::blocking::stdintf::org_freedesktop_dbus::Properties;
use dbus::blocking::Connection;
use dbus::message::MatchRule;
use dbus::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const REGISTRY: &str = "org.a11y.atspi.Registry";
const ROOT: &str = "/org/a11y/atspi/accessible/root";
const NULL: &str = "/org/a11y/atspi/null";
const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const ACTION: &str = "org.a11y.atspi.Action";
const COMPONENT: &str = "org.a11y.atspi.Component";
const SELECTION: &str = "org.a11y.atspi.Selection";
const TEXT: &str = "org.a11y.atspi.Text";
const EDITABLE: &str = "org.a11y.atspi.EditableText";
const VALUE: &str = "org.a11y.atspi.Value";
const STATUS: &str = "org.a11y.Status";

const CALL_LIMIT: Duration = Duration::from_millis(500);
/// An action may take longer: the app does its work before it answers.
const PRESS_LIMIT: Duration = Duration::from_secs(3);
const READ_LIMIT: Duration = Duration::from_millis(2500);
/// How long an app gets to build its tree after it was asked for the first time.
const WAKE_LIMIT: Duration = Duration::from_millis(1500);
const MAX_ELEMENTS: usize = 150;
const MAX_NODES: usize = 4000;
const MAX_DEPTH: usize = 60;
const MAX_CHILDREN: usize = 300;
const MAX_VALUE: i32 = 200;

/// Parts of the desktop itself, which are always "showing".
const NOT_APPS: &[&str] = &["gnome-shell", "gjs", "ibus-extension-gtk3", "gsconnect"];

// ─── Roles and states (atspi-constants.h) ────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    /// Something to press.
    Press,
    /// Rows and items, which only some apps let you press.
    Item,
    /// Holds text the user can change.
    Edit,
    /// Text to read.
    Quiet,
    /// Only holds other things.
    Box,
}

fn role(number: u32) -> (&'static str, Kind) {
    use Kind::*;
    match number {
        2 => ("alert", Quiet),
        7 => ("check box", Press),
        8 => ("check menu item", Press),
        10 | 57 => ("column header", Item),
        11 => ("combo box", Press),
        12 => ("date", Press),
        15 => ("dial", Press),
        26 => ("icon", Item),
        29 => ("label", Quiet),
        32 => ("list item", Item),
        33 => ("menu", Press),
        35 => ("menu item", Press),
        37 => ("tab", Press),
        40 => ("password field", Edit),
        43 => ("button", Press),
        44 => ("radio button", Press),
        45 => ("radio menu item", Press),
        51 => ("slider", Press),
        52 => ("spin button", Press),
        56 => ("cell", Quiet),
        60 => ("terminal", Edit),
        61 => ("text", Quiet),
        62 => ("toggle button", Press),
        73 => ("paragraph", Quiet),
        79 => ("text field", Edit),
        83 => ("heading", Quiet),
        88 => ("link", Press),
        90 => ("row", Item),
        91 => ("tree item", Item),
        101 => ("notification", Quiet),
        102 => ("info bar", Quiet),
        116 => ("text", Quiet),
        129 => ("menu button", Press),
        130 => ("switch", Press),
        _ => ("group", Box),
    }
}

const FRAME: u32 = 23;
const PASSWORD: u32 = 40;
/// Windows an app opens on top of its main one: dialogs, menus, popups, alerts.
const ON_TOP: &[u32] = &[2, 16, 41, 69];
const WINDOWS: &[u32] = &[2, 16, 23, 69];

const ACTIVE: u32 = 1;
const CHECKED: u32 = 4;
const EDITABLE_STATE: u32 = 7;
const ENABLED: u32 = 8;
const EXPANDED: u32 = 10;
const FOCUSABLE: u32 = 11;
const FOCUSED: u32 = 12;
const PRESSED: u32 = 20;
const SELECTABLE: u32 = 22;
const SELECTED: u32 = 23;
const SENSITIVE: u32 = 24;
const SHOWING: u32 = 25;
const CHECKABLE: u32 = 41;

#[derive(Clone, Copy, Default)]
struct States(u64);

impl States {
    fn has(self, state: u32) -> bool {
        self.0 >> state & 1 == 1
    }
}

/// Actions that press an element. Apps offer many more under other names, such as
/// "clipboard.cut" on every GTK label, which would do something else.
const PRESSES: &[&str] = &["click", "press", "activate", "jump", "toggle", "open", "dodefault", "select"];
const MENUS: &[&str] = &["showcontextmenu", "showmenu", "contextmenu", "menu", "popupmenu"];

fn action_index(names: &[String], wanted: &[&str]) -> Option<i32> {
    let squash = |s: &String| s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect::<String>();
    // A dot marks an app's internal command.
    let names: Vec<String> = names.iter().map(|n| if n.contains('.') { String::new() } else { squash(n) }).collect();
    wanted.iter().find_map(|w| names.iter().position(|n| n == w)).map(|i| i as i32)
}

// ─── Nodes ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, PartialEq)]
struct Node {
    bus: String,
    path: String,
}

/// What it takes to find an element again, and to notice that it became something else.
#[derive(Debug, Clone, Default)]
pub struct Handle {
    node: Node,
    window: Node,
    role: u32,
    name: String,
}

struct Bus(Connection);

type Reply<T> = Result<T, dbus::Error>;

impl Bus {
    fn open() -> Result<Self, String> {
        let session = Connection::new_session().map_err(|e| e.to_string())?;
        let proxy = session.with_proxy("org.a11y.Bus", "/org/a11y/bus", CALL_LIMIT);
        let (address,): (String,) = proxy.method_call("org.a11y.Bus", "GetAddress", ()).map_err(|e| e.to_string())?;
        Connection::new_address(&address).map(Bus).map_err(|e| e.to_string())
    }

    fn call_within<R: ReadAll, A: AppendAll>(&self, limit: Duration, n: &Node, interface: &str, method: &str, args: A) -> Reply<R> {
        let path = Path::new(n.path.as_str()).map_err(|e| dbus::Error::new_failed(&e))?;
        self.0.with_proxy(n.bus.as_str(), path, limit).method_call(interface, method, args)
    }

    fn call<R: ReadAll, A: AppendAll>(&self, n: &Node, interface: &str, method: &str, args: A) -> Reply<R> {
        self.call_within(CALL_LIMIT, n, interface, method, args)
    }

    fn property<T: for<'z> dbus::arg::Get<'z> + 'static>(&self, n: &Node, interface: &str, name: &str) -> Reply<T> {
        let path = Path::new(n.path.as_str()).map_err(|e| dbus::Error::new_failed(&e))?;
        self.0.with_proxy(n.bus.as_str(), path, CALL_LIMIT).get(interface, name)
    }

    fn states(&self, n: &Node) -> Reply<States> {
        let (words,): (Vec<u32>,) = self.call(n, ACCESSIBLE, "GetState", ())?;
        let word = |i: usize| words.get(i).copied().unwrap_or(0) as u64;
        Ok(States(word(0) | word(1) << 32))
    }

    fn role(&self, n: &Node) -> Reply<u32> {
        self.call(n, ACCESSIBLE, "GetRole", ()).map(|(r,)| r)
    }

    /// The name; without one the description, or the text inside something to press.
    fn name(&self, n: &Node, number: u32) -> Reply<String> {
        let name = tidy(&self.property::<String>(n, ACCESSIBLE, "Name")?);
        if !name.is_empty() {
            return Ok(name);
        }
        let description = tidy(&self.property::<String>(n, ACCESSIBLE, "Description").unwrap_or_default());
        if description.is_empty() && matches!(role(number).1, Kind::Press | Kind::Item) {
            let mut inside = Vec::new();
            self.texts(n, 4, &mut inside);
            return Ok(inside.join(", "));
        }
        Ok(description)
    }

    /// The first few texts below a node.
    fn texts(&self, n: &Node, depth: u32, out: &mut Vec<String>) {
        for child in self.children(n).unwrap_or_default().iter().take(8) {
            if out.len() >= 3 {
                return;
            }
            let quiet = self.role(child).is_ok_and(|r| role(r).1 == Kind::Quiet);
            let name = if quiet { self.property::<String>(child, ACCESSIBLE, "Name").unwrap_or_default() } else { String::new() };
            match tidy(&name) {
                name if !name.is_empty() => out.push(name),
                _ if depth > 0 => self.texts(child, depth - 1, out),
                _ => {}
            }
        }
    }

    fn parent(&self, n: &Node) -> Option<Node> {
        let (bus, path) = self.property::<(String, Path<'static>)>(n, ACCESSIBLE, "Parent").ok()?;
        Some(Node { bus, path: path.to_string() })
    }

    fn children(&self, n: &Node) -> Reply<Vec<Node>> {
        let (list,): (Vec<(String, Path<'static>)>,) = self.call(n, ACCESSIBLE, "GetChildren", ())?;
        Ok(list
            .into_iter()
            .map(|(bus, path)| Node { bus, path: path.to_string() })
            .filter(|c| c.path != NULL && !c.bus.is_empty())
            .collect())
    }

    fn interfaces(&self, n: &Node) -> Vec<String> {
        self.call(n, ACCESSIBLE, "GetInterfaces", ()).map(|(list,)| list).unwrap_or_default()
    }

    /// Names of an element's actions, in their order.
    fn actions(&self, n: &Node) -> Vec<String> {
        let list: Reply<(Vec<(String, String, String)>,)> = self.call(n, ACTION, "GetActions", ());
        let named = |(i, a): (usize, (String, String, String))| {
            if a.0.contains('.') {
                return a.0;
            }
            // The list holds translated names, and Chromium leaves them empty.
            self.call(n, ACTION, "GetName", (i as i32,)).map(|(name,)| name).unwrap_or(a.0)
        };
        list.map(|(l,)| l.into_iter().enumerate().take(12).map(named).collect()).unwrap_or_default()
    }

    fn apps(&self) -> Vec<(Node, String)> {
        let root = Node { bus: REGISTRY.to_string(), path: ROOT.to_string() };
        let apps = self.children(&root).unwrap_or_default();
        apps.into_iter()
            .filter_map(|app| {
                let name = self.property::<String>(&app, ACCESSIBLE, "Name").ok()?;
                (!NOT_APPS.contains(&name.as_str())).then_some((app, name))
            })
            .collect()
    }

    fn is_focused(&self, n: &Node) -> bool {
        self.states(n).map(|s| s.has(FOCUSED)).unwrap_or(false)
    }

    /// Moves the keyboard to an element and makes sure it arrived.
    fn focus(&self, n: &Node) -> bool {
        if self.is_focused(n) {
            return true;
        }
        let _: Reply<(bool,)> = self.call(n, COMPONENT, "GrabFocus", ());
        within(Duration::from_millis(400), || self.is_focused(n))
    }

    /// Selects an item in its list.
    fn select(&self, n: &Node) -> bool {
        let Some(parent) = self.parent(n) else { return false };
        let Ok((index,)) = self.call::<(i32,), _>(n, ACCESSIBLE, "GetIndexInParent", ()) else { return false };
        let selected: Reply<(bool,)> = self.call(&parent, SELECTION, "SelectChild", (index,));
        index >= 0 && matches!(selected, Ok((true,)))
    }
}

fn within(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

/// One line without the marks that stand for embedded objects.
fn tidy(text: &str) -> String {
    text.replace('\u{fffc}', " ").split_whitespace().collect::<Vec<_>>().join(" ")
}

fn timed_out(e: &dbus::Error) -> bool {
    matches!(e.name(), Some("org.freedesktop.DBus.Error.NoReply" | "org.freedesktop.DBus.Error.Timeout" | "org.freedesktop.DBus.Error.TimedOut"))
}

// ─── Reading a window ────────────────────────────────────────────────────────

struct Reading<'a> {
    bus: &'a Bus,
    window: &'a Node,
    deadline: Instant,
    nodes: usize,
    silent: u32,
    out: Vec<Element>,
}

impl Reading<'_> {
    fn over(&self) -> bool {
        self.out.len() >= MAX_ELEMENTS || self.nodes >= MAX_NODES || self.silent >= 2 || Instant::now() >= self.deadline
    }

    /// `told` is the name of what is around this node, so its label isn't listed again.
    fn visit(&mut self, node: &Node, depth: usize, told: &str) {
        if depth > MAX_DEPTH || self.over() {
            return;
        }
        self.nodes += 1;
        let states = match self.bus.states(node) {
            Ok(states) => states,
            Err(e) => {
                self.silent += timed_out(&e) as u32;
                return;
            }
        };
        if !states.has(SHOWING) {
            return;
        }
        let number = self.bus.role(node).unwrap_or(0);
        let element = self.element(node, number, states, told);
        let told = match &element {
            Some(e) if !e.full_name.is_empty() => e.full_name.clone(),
            _ => told.to_string(),
        };
        if let Some(mut element) = element {
            element.id = self.out.len() as u64 + 1;
            self.out.push(element);
        }
        for child in self.bus.children(node).unwrap_or_default().iter().take(MAX_CHILDREN) {
            self.visit(child, depth + 1, &told);
        }
    }

    /// None for what is only structure, can't be used, or has no name to choose it by.
    fn element(&self, node: &Node, number: u32, states: States, told: &str) -> Option<Element> {
        let (mut role, mut kind) = role(number);
        // A read-only field is text, and any text may turn out to be a field.
        if kind != Kind::Press && kind != Kind::Item && states.has(EDITABLE_STATE) {
            kind = Kind::Edit;
            if matches!(role, "group" | "text" | "paragraph" | "label" | "cell") {
                role = "text field";
            }
        }
        if kind == Kind::Box {
            return None;
        }
        let name = self.bus.name(node, number).ok()?;
        match kind {
            Kind::Quiet if name.is_empty() || told.contains(&name) => return None,
            Kind::Press | Kind::Item if name.is_empty() => return None,
            Kind::Item if !states.has(SELECTABLE) && !states.has(FOCUSABLE) => {
                if action_index(&self.bus.actions(node), PRESSES).is_none() {
                    return None;
                }
            }
            // GTK wraps some buttons in another one of the same name that does nothing.
            Kind::Press if states.has(SENSITIVE) && !states.has(FOCUSABLE) && !states.has(SELECTABLE) => {
                if action_index(&self.bus.actions(node), PRESSES).is_none() {
                    return None;
                }
            }
            _ => {}
        }
        Some(Element {
            id: 0,
            role,
            value: self.value(node, number, kind, states),
            focused: states.has(FOCUSED),
            enabled: states.has(ENABLED) || states.has(SENSITIVE),
            handle: Handle { node: node.clone(), window: self.window.clone(), role: number, name: name.clone() },
            full_name: name,
        })
    }

    fn value(&self, node: &Node, number: u32, kind: Kind, states: States) -> String {
        if number == PASSWORD {
            return String::new();
        }
        if kind == Kind::Edit {
            let text: Reply<(String,)> = self.bus.call(node, TEXT, "GetText", (0i32, MAX_VALUE));
            return text.map(|(t,)| tidy(&t)).unwrap_or_default();
        }
        if matches!(number, 15 | 51 | 52) {
            return self.bus.property::<f64>(node, VALUE, "CurrentValue").map(|n| n.to_string()).unwrap_or_default();
        }
        let on = states.has(CHECKED) || states.has(PRESSED);
        let text = match kind {
            _ if matches!(number, 7 | 8 | 44 | 45 | 62 | 130) || states.has(CHECKABLE) => if on { "on" } else { "off" },
            _ if states.has(SELECTED) => "selected",
            Kind::Press if states.has(EXPANDED) => "open",
            _ => "",
        };
        text.to_string()
    }
}

/// Chrome and other Chromium apps only build their tree once something asks a window for its
/// attributes; until then the window has no children.
fn wake(bus: &Bus, window: &Node) {
    let has_children = || bus.children(window).map(|c| !c.is_empty()).unwrap_or(false);
    if has_children() {
        return;
    }
    let _: Reply<(dbus::arg::PropMap,)> = bus.call(window, ACCESSIBLE, "GetAttributes", ());
    let _: Reply<(Vec<(u32, Vec<(String, Path<'static>)>)>,)> = bus.call(window, ACCESSIBLE, "GetRelationSet", ());
    if within(WAKE_LIMIT, has_children) {
        // The page inside the window follows a little later.
        std::thread::sleep(Duration::from_millis(500));
    }
}

// ─── The service ─────────────────────────────────────────────────────────────

pub struct AtSpi {
    /// Follows which window is in front while the connection is open.
    watcher: Option<Arc<Watcher>>,
}

impl AtSpi {
    pub fn open() -> Self {
        Self { watcher: switched_on::acquire() }
    }

    /// The window in front and its app's name. Some apps keep calling themselves active in the
    /// background, so the one that was activated last decides.
    fn front(&self, bus: &Bus) -> Option<(Node, Node, String)> {
        let mut active = Vec::new();
        for (app, name) in bus.apps() {
            for window in bus.children(&app).unwrap_or_default() {
                if bus.states(&window).is_ok_and(|s| s.has(ACTIVE) && s.has(SHOWING)) {
                    active.push((app.clone(), window, name.clone()));
                }
            }
        }
        let last = self.watcher.as_ref().and_then(|w| w.activated.lock().unwrap().clone());
        if let Some(at) = active.iter().position(|(_, window, _)| Some(window) == last.as_ref()) {
            return Some(active.swap_remove(at));
        }
        active.pop()
    }

    /// The bus, if the element is still what it was.
    fn check(&self, element: &Element) -> Result<Bus, Failure> {
        let bus = Bus::open().map_err(Failure::Other)?;
        let handle = &element.handle;
        let same = bus.states(&handle.node).is_ok_and(|s| s.has(SHOWING))
            && bus.role(&handle.node).is_ok_and(|r| r == handle.role)
            && bus.name(&handle.node, handle.role).is_ok_and(|n| n == handle.name);
        if same { Ok(bus) } else { Err(Failure::Stale) }
    }

    /// Presses a key for an element that has the focus, if its window is really the one in
    /// front: keys go to the front window, whatever that is.
    fn key_for(&self, bus: &Bus, element: &Element, key: &str) -> Result<(), Failure> {
        let in_front = self.front(bus).is_some_and(|(_, window, _)| window == element.handle.window);
        let node = &element.handle.node;
        // In some lists the list has the focus and the row is selected.
        let in_list = || bus.states(node).is_ok_and(|s| s.has(SELECTED)) && bus.parent(node).is_some_and(|p| bus.is_focused(&p));
        if !in_front || !(bus.focus(node) || in_list()) {
            return Err(Failure::Other(format!("{} can't be pressed this way, only by its place on the screen", element.label())));
        }
        input::press_key(key).map_err(Failure::Other)
    }
}

impl Drop for AtSpi {
    fn drop(&mut self) {
        switched_on::release();
    }
}

impl UiTree for AtSpi {
    fn available(&self) -> bool {
        Bus::open().is_ok()
    }

    fn read(&self) -> Window {
        let Ok(bus) = Bus::open() else { return Window::default() };
        let Some((app, window, app_name)) = self.front(&bus) else { return Window::default() };
        wake(&bus, &window);
        let title = bus.name(&window, FRAME).unwrap_or_default();
        let mut reading =
            Reading { bus: &bus, window: &window, deadline: Instant::now() + READ_LIMIT, nodes: 0, silent: 0, out: Vec::new() };
        // Open menus and dialogs come first: they are on top.
        for other in bus.children(&app).unwrap_or_default() {
            if other != window && bus.role(&other).is_ok_and(|r| ON_TOP.contains(&r)) {
                reading.visit(&other, 0, "");
            }
        }
        reading.visit(&window, 0, &title);
        Window { app: display_name(&app_name), title: title.clone(), elements: reading.out }
    }

    fn windows(&self) -> Vec<OpenWindow> {
        let Ok(bus) = Bus::open() else { return Vec::new() };
        let front = self.front(&bus).map(|(_, window, _)| window);
        let mut open = Vec::new();
        for (app, name) in bus.apps() {
            for window in bus.children(&app).unwrap_or_default() {
                let title = bus.name(&window, FRAME).unwrap_or_default();
                let is_window = bus.role(&window).is_ok_and(|r| WINDOWS.contains(&r))
                    && bus.states(&window).is_ok_and(|s| s.has(SHOWING));
                if is_window && !title.is_empty() {
                    open.push(OpenWindow { app: display_name(&name), title, active: Some(&window) == front.as_ref() });
                }
            }
        }
        open
    }

    fn press(&self, element: &Element, button: Button, count: u32) -> Result<(), Failure> {
        let bus = self.check(element)?;
        let node = &element.handle.node;
        if !element.enabled {
            return Err(Failure::Other(format!("{} is switched off", element.label())));
        }
        let is_field = role(element.handle.role).1 == Kind::Edit || element.role == "text field";
        if is_field && button == Button::Left && bus.focus(node) {
            return Ok(());
        }
        let wanted = if button == Button::Left { PRESSES } else { MENUS };
        if let Some(index) = action_index(&bus.actions(node), wanted) {
            for _ in 0..count {
                match bus.call_within::<(bool,), _>(PRESS_LIMIT, node, ACTION, "DoAction", (index,)) {
                    Ok((true,)) => {}
                    Ok((false,)) => return Err(Failure::Other(format!("{} didn't react", element.label()))),
                    // It may be showing a dialog and answer only when that closes. Never twice.
                    Err(e) if timed_out(&e) => return Ok(()),
                    Err(e) => return Err(Failure::Other(format!("{} can't be pressed: {e}", element.label()))),
                }
            }
            return Ok(());
        }
        match (button, count) {
            (Button::Right, _) => self.key_for(&bus, element, "Menu"),
            (Button::Left, 1) if bus.select(node) => Ok(()),
            (Button::Left, 1) => self.key_for(&bus, element, "space"),
            // The keyboard's way to open the selected item.
            (Button::Left, _) => {
                bus.select(node);
                self.key_for(&bus, element, "Enter")
            }
        }
    }

    fn enter_text(&self, element: &Element, text: &str) -> Result<bool, Failure> {
        let bus = self.check(element)?;
        let node = &element.handle.node;
        // Also so that a following Enter goes to this field.
        let focused = bus.focus(node);

        // Byte and character counts only agree for ASCII, and apps differ in which they expect.
        let simple = text.bytes().all(|b| (b' '..=b'~').contains(&b));
        if simple && bus.interfaces(node).iter().any(|i| i == EDITABLE) && insert(&bus, node, text) {
            return Ok(true);
        }
        let in_front = self.front(&bus).is_some_and(|(_, window, _)| window == element.handle.window);
        if focused && in_front {
            Ok(false)
        } else {
            Err(Failure::Other(format!(
                "{} can't be filled this way. Click its place on the screen first, then type without an element",
                element.label()
            )))
        }
    }
}

/// Puts text where the cursor is, replacing a selection as typing would. False when the field
/// didn't change.
fn insert(bus: &Bus, node: &Node, text: &str) -> bool {
    let count = || bus.property::<i32>(node, TEXT, "CharacterCount").ok();
    let mut at = bus.property::<i32>(node, TEXT, "CaretOffset").unwrap_or(0).max(0);
    if let Ok((start, end)) = bus.call::<(i32, i32), _>(node, TEXT, "GetSelection", (0i32,)) {
        if start >= 0 && end > start {
            let _: Reply<(bool,)> = bus.call(node, EDITABLE, "DeleteText", (start, end));
            at = start;
        }
    }
    let Some(before) = count() else { return false };
    let done: Reply<(bool,)> = bus.call(node, EDITABLE, "InsertText", (at, text, text.len() as i32));
    matches!(done, Ok((true,))) && within(Duration::from_millis(300), || count().is_some_and(|n| n > before))
}

/// "org.gnome.Nautilus" is "Files" to its users.
fn display_name(app: &str) -> String {
    apps::name_of(app).unwrap_or_else(|| {
        let is_id = app.matches('.').count() >= 2 && !app.contains(' ');
        if is_id { app.rsplit('.').next().unwrap_or(app) } else { app }.to_string()
    })
}

// ─── Which window came to the front last ─────────────────────────────────────

struct Watcher {
    activated: Mutex<Option<Node>>,
    stop: AtomicBool,
}

impl Watcher {
    fn start() -> Arc<Self> {
        let watcher = Arc::new(Self { activated: Mutex::default(), stop: AtomicBool::new(false) });
        let shared = watcher.clone();
        std::thread::spawn(move || {
            if let Err(e) = shared.watch() {
                eprintln!("[agent] can't follow the active window: {e}");
            }
        });
        watcher
    }

    fn watch(self: &Arc<Self>) -> Result<(), String> {
        let bus = Bus::open()?;
        let registry = Node { bus: REGISTRY.to_string(), path: "/org/a11y/atspi/registry".to_string() };
        // Apps only report what somebody registered for.
        for event in ["window:activate", "object:state-changed:active"] {
            let args = (event, Vec::<String>::new(), "");
            let new: Reply<()> = bus.call(&registry, REGISTRY, "RegisterEvent", args);
            if new.is_err() {
                let _: Reply<()> = bus.call(&registry, REGISTRY, "RegisterEvent", (event,));
            }
        }
        let came_to_front = |message: &dbus::Message, shared: &Self| {
            if let (Some(bus), Some(path)) = (message.sender(), message.path()) {
                *shared.activated.lock().unwrap() = Some(Node { bus: bus.to_string(), path: path.to_string() });
            }
        };
        let shared = self.clone();
        let rule = MatchRule::new_signal("org.a11y.atspi.Event.Window", "Activate");
        bus.0.add_match(rule, move |_: (), _, m| {
            came_to_front(m, &shared);
            true
        })
        .map_err(|e| e.to_string())?;
        let shared = self.clone();
        let rule = MatchRule::new_signal("org.a11y.atspi.Event.Object", "StateChanged");
        bus.0.add_match(rule, move |(state, on): (String, i32), _, m| {
            if state == "active" && on == 1 {
                came_to_front(m, &shared);
            }
            true
        })
        .map_err(|e| e.to_string())?;
        while !self.stop.load(Ordering::Relaxed) {
            bus.0.process(Duration::from_millis(250)).map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

// ─── The desktop's accessibility switch ──────────────────────────────────────

/// Apps only describe themselves fully while the desktop's accessibility switch is on. It is on
/// while at least one agent connection is open, and goes back to what it was afterwards.
mod switched_on {
    use super::*;

    struct Shared {
        open: u32,
        restore: bool,
        watcher: Option<Arc<Watcher>>,
    }

    static SHARED: Mutex<Shared> = Mutex::new(Shared { open: 0, restore: false, watcher: None });

    pub fn acquire() -> Option<Arc<Watcher>> {
        let mut shared = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        if shared.open == 0 {
            // The setting is saved by the desktop. A note tells the next start that it was us, in
            // case this app ends before it can switch it back.
            let left_on = note().is_some_and(|n| n.exists());
            let is_on = get("IsEnabled");
            shared.restore = left_on || is_on == Some(false);
            if is_on == Some(false) {
                if let Some(note) = note() {
                    let _ = note.parent().map(std::fs::create_dir_all);
                    let _ = std::fs::write(note, "");
                }
                set(true);
            }
            shared.watcher = Some(Watcher::start());
        }
        shared.open += 1;
        shared.watcher.clone()
    }

    pub fn release() {
        let mut shared = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        shared.open = shared.open.saturating_sub(1);
        if shared.open > 0 {
            return;
        }
        if let Some(watcher) = shared.watcher.take() {
            watcher.stop.store(true, Ordering::Relaxed);
        }
        if std::mem::take(&mut shared.restore) {
            switch_back();
        }
    }

    /// Undoes what an earlier run of this app left behind.
    pub fn recover() {
        let shared = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        if shared.open == 0 && note().is_some_and(|n| n.exists()) {
            switch_back();
        }
    }

    fn switch_back() {
        // Someone who started a screen reader meanwhile needs it on.
        if get("ScreenReaderEnabled") != Some(true) {
            set(false);
        }
        if let Some(note) = note() {
            let _ = std::fs::remove_file(note);
        }
    }

    fn note() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))?;
        Some(base.join("com.adhil.pzync").join("accessibility_was_off"))
    }

    fn get(name: &str) -> Option<bool> {
        let session = Connection::new_session().ok()?;
        session.with_proxy("org.a11y.Bus", "/org/a11y/bus", CALL_LIMIT).get(STATUS, name).ok()
    }

    fn set(on: bool) {
        let Ok(session) = Connection::new_session() else { return };
        let set: Reply<()> = session.with_proxy("org.a11y.Bus", "/org/a11y/bus", CALL_LIMIT).set(STATUS, "IsEnabled", on);
        if let Err(e) = set {
            eprintln!("[agent] could not change the accessibility setting: {e}");
        }
    }
}

pub use switched_on::recover;

#[cfg(test)]
mod tests {
    use super::*;

    fn actions(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn only_real_presses_count_as_actions() {
        assert_eq!(action_index(&actions(&["Click"]), PRESSES), Some(0));
        assert_eq!(action_index(&actions(&["showContextMenu", "press"]), PRESSES), Some(1));
        assert_eq!(action_index(&actions(&["showContextMenu", "press"]), MENUS), Some(0));
        // What GTK 4 offers on every label and list row.
        let gtk = actions(&["clipboard.cut", "selection.delete", "link.open", "listitem.scroll-to", "window.close"]);
        assert_eq!(action_index(&gtk, PRESSES), None);
        assert_eq!(action_index(&[], PRESSES), None);
    }

    #[test]
    fn names_are_one_clean_line() {
        assert_eq!(tidy("  New\n\tFolder\u{fffc} "), "New Folder");
        assert_eq!(display_name("org.example.Unknown"), "Unknown");
        assert_eq!(display_name("Google Chrome"), "Google Chrome");
    }

    #[test]
    fn states_span_two_words() {
        let states = States(1 << SHOWING | 1 << CHECKABLE);
        assert!(states.has(SHOWING) && states.has(CHECKABLE) && !states.has(ACTIVE));
    }

    /// Reads the real window in front and changes nothing in it:
    /// `cargo test --lib reads_the_front_window -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn reads_the_front_window() {
        let ui = AtSpi::open();
        std::thread::sleep(Duration::from_millis(500));
        for w in ui.windows() {
            println!("window {:?} {:?}{}", w.app, w.title, if w.active { "  <- front" } else { "" });
        }
        let started = Instant::now();
        let window = ui.read();
        println!("\n{:?} {:?}: {} elements in {:?}", window.app, window.title, window.elements.len(), started.elapsed());
        for e in &window.elements {
            println!("[{}] {} {:?} {:?}{}{}", e.id, e.role, e.full_name, e.value, if e.focused { " focused" } else { "" }, if e.enabled { "" } else { " off" });
        }
    }

    /// Presses and types in a window of its own, whose title has to be given:
    /// `SOCKLINK_TEST_WINDOW=... cargo test --lib uses_a_test_window -- --ignored --nocapture`
    /// `SOCKLINK_TEST_STEPS` holds steps such as `type:Your name=cats;press:Save;open:Alpha`.
    #[test]
    #[ignore]
    fn uses_a_test_window() {
        let title = std::env::var("SOCKLINK_TEST_WINDOW").expect("SOCKLINK_TEST_WINDOW");
        let ui = AtSpi::open();
        std::thread::sleep(Duration::from_millis(500));
        for step in std::env::var("SOCKLINK_TEST_STEPS").unwrap().split(';') {
            let window = ui.read();
            assert!(window.title.contains(&title), "{:?} is in front, not the test window", window.title);
            let (what, name) = step.split_once(':').unwrap();
            let (name, text) = name.split_once('=').unwrap_or((name, ""));
            let is_field = |e: &Element| e.role.contains("field");
            let fits = |e: &&Element| e.full_name.starts_with(name) && (is_field(e) == (what == "type"));
            let element = window.elements.iter().find(fits).unwrap_or_else(|| panic!("no {name}: {:?}", window.elements));
            let result = match what {
                "type" => ui.enter_text(element, text).and_then(|done| {
                    if !done {
                        input::type_text(text, &|| false).map_err(Failure::Other)?;
                    }
                    Ok(format!("typed {}", if done { "directly" } else { "on the keyboard" }))
                }),
                "open" => ui.press(element, Button::Left, 2).map(|_| "opened".to_string()),
                _ => ui.press(element, Button::Left, 1).map(|_| "pressed".to_string()),
            };
            println!("{step} -> {result:?}");
            std::thread::sleep(Duration::from_millis(700));
            // What was there before must not be taken for what is there now.
            println!("  the same element again: {:?}", ui.check(element).map(|_| "still there").map_err(|e| format!("{e:?}")));
        }
        let window = ui.read();
        println!("now {:?}", window.title);
        for e in &window.elements {
            println!("  [{}] {} {:?} {:?}{}", e.id, e.role, e.full_name, e.value, if e.focused { " focused" } else { "" });
        }
    }
}
