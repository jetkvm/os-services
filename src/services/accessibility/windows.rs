//! The Windows reader. The window list comes from the window manager. The
//! controls come from UI Automation, which fetches the foreground window
//! with all its controls in one request to the application, so a walk
//! costs no further calls across processes.
//!
//! The program runs at the user's integrity level. Windows shows such a
//! program no controls of an elevated window, of the UAC prompt or of the
//! lock screen: those windows give an empty tree.

use super::tree::{Bounds, Next, Node, Tree, Unread, Window};
use crate::protocol::ElementState;
use std::{
    collections::HashMap,
    path::Path,
    sync::{Mutex, PoisonError},
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::{BOOL, PWSTR},
    Win32::{
        Foundation::{CloseHandle, HWND, LPARAM, RECT},
        Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS},
        System::{
            Com::{
                CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
                COINIT_MULTITHREADED,
            },
            Threading::{
                OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION,
            },
            Variant::{VARIANT, VT_BOOL, VT_BSTR, VT_I4},
        },
        UI::{
            Accessibility::{
                AutomationElementMode, AutomationElementMode_Full, AutomationElementMode_None,
                CUIAutomation8, IUIAutomation2, IUIAutomationCacheRequest, IUIAutomationElement,
                ToggleState_On, TreeScope, TreeScope_Children, TreeScope_Element,
                TreeScope_Subtree, UIA_BoundingRectanglePropertyId, UIA_ControlTypePropertyId,
                UIA_HasKeyboardFocusPropertyId, UIA_IsEnabledPropertyId, UIA_IsOffscreenPropertyId,
                UIA_IsPasswordPropertyId, UIA_NamePropertyId,
                UIA_SelectionItemIsSelectedPropertyId, UIA_ToggleToggleStatePropertyId,
                UIA_ValueValuePropertyId, UIA_CONTROLTYPE_ID, UIA_PROPERTY_ID,
            },
            WindowsAndMessaging::{
                EnumWindows, GetClassNameW, GetForegroundWindow, GetWindowLongW, GetWindowTextW,
                GetWindowThreadProcessId, IsIconic, IsWindowVisible, GWL_EXSTYLE, WS_EX_TOOLWINDOW,
            },
        },
    },
};

/// How long UI Automation waits for an application to accept a request,
/// and then for its answer. The defaults are 2 and 20 seconds, and the KVM
/// waits less than that.
const CONNECTION_TIMEOUT_MS: u32 = 1000;
const TRANSACTION_TIMEOUT_MS: u32 = 2000;
/// A read ends after this time with the controls it has. An application
/// that does not answer can hold it for one more timeout.
pub const READ_BUDGET: Duration = Duration::from_secs(4);
/// An application that is building its tree fails a request that works a
/// moment later.
const FETCH_ATTEMPTS: usize = 3;
const FETCH_RETRY: Duration = Duration::from_millis(40);
/// A request that fails later than this is not sent again: the application
/// had its time to answer.
const FETCH_RETRY_WITHIN: Duration = Duration::from_millis(500);
/// Levels below the window. Deeper controls belong to a tree that loops.
const MAX_DEPTH: usize = 64;

/// The control types by their id, from 50000.
const ROLES: [&str; 41] = [
    "Button",
    "Calendar",
    "CheckBox",
    "ComboBox",
    "Edit",
    "Hyperlink",
    "Image",
    "ListItem",
    "List",
    "Menu",
    "MenuBar",
    "MenuItem",
    "ProgressBar",
    "RadioButton",
    "ScrollBar",
    "Slider",
    "Spinner",
    "StatusBar",
    "Tab",
    "TabItem",
    "Text",
    "ToolBar",
    "ToolTip",
    "Tree",
    "TreeItem",
    "Custom",
    "Group",
    "Thumb",
    "DataGrid",
    "DataItem",
    "Document",
    "SplitButton",
    "Window",
    "Pane",
    "Header",
    "HeaderItem",
    "Table",
    "TitleBar",
    "Separator",
    "SemanticZoom",
    "AppBar",
];
const FIRST_ROLE: i32 = 50000;

/// The control types the user operates.
const OPERABLE: [&str; 15] = [
    "Button",
    "CheckBox",
    "ComboBox",
    "DataItem",
    "Document",
    "Edit",
    "Hyperlink",
    "ListItem",
    "MenuItem",
    "RadioButton",
    "Slider",
    "Spinner",
    "SplitButton",
    "TabItem",
    "TreeItem",
];

/// The class of the windows of Chromium and Electron applications. Windows
/// has no call that switches their page tree off again: the application
/// decides when to drop it. With the tree on, Edge took 5.59 s of CPU time
/// in a quiet minute, against 5.23 s with the tree off.
const CHROMIUM_CLASS: &str = "Chrome_WidgetWin_";
/// How long a read waits for the page tree of a Chromium application that
/// it is the first to ask, at most half of the time that the read has left.
/// Edge on an N100 had the whole tree 570 ms after the first request.
const TREE_WAIT: Duration = Duration::from_millis(500);
/// A Chromium application without a read for this long can have dropped
/// the tree of its pages, so the next read waits for it again.
const TREE_IDLE: Duration = Duration::from_secs(60);

/// Whether a read of process `process` at `now` must wait for the tree of
/// its pages: no read of it in the last `TREE_IDLE`.
fn needs_tree_wait(process: u32, now: Instant) -> bool {
    static LAST_READS: Mutex<Option<HashMap<u32, Instant>>> = Mutex::new(None);
    let mut last_reads = LAST_READS.lock().unwrap_or_else(PoisonError::into_inner);
    let last_reads = last_reads.get_or_insert_with(HashMap::new);
    last_reads.retain(|_, read| now.duration_since(*read) < TREE_IDLE);
    last_reads.insert(process, now).is_none()
}

/// Reads the windows on screen and the controls of the foreground window.
pub fn read(tree: &mut Tree) -> Result<(), Unread> {
    // Declared first, so COM ends after every COM object of the read.
    let _com = Com::start()?;
    let foreground = unsafe { GetForegroundWindow() };
    for window in windows_on_screen() {
        tree.window(Window {
            focused: window.handle == foreground,
            bounds: window.bounds,
            application: window.application,
            title: window.title,
        });
    }
    if foreground.0.is_null() {
        return Ok(());
    }
    // The window list still helps without the controls.
    let finished = controls(tree, foreground).unwrap_or_else(|error| {
        eprintln!("ipkvm-os-services: accessibility: no controls: {error}");
        false
    });
    if !finished {
        tree.cut_short();
    }
    Ok(())
}

/// COM on this thread, until the value drops.
struct Com;

impl Com {
    fn start() -> Result<Self, Unread> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .map_err(|error| Unread::Failed(format!("COM did not start: {error}")))?;
        Ok(Self)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

/// Adds the controls of `window` to the tree. False when the read ended
/// before the walk did.
fn controls(tree: &mut Tree, window: HWND) -> windows::core::Result<bool> {
    let automation: IUIAutomation2 =
        unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) }?;
    unsafe {
        automation.SetConnectionTimeout(CONNECTION_TIMEOUT_MS)?;
        automation.SetTransactionTimeout(TRANSACTION_TIMEOUT_MS)?;
    }
    // The single call that takes the window handle and a request hangs on
    // some applications; a call for the window and a call for its cache do
    // not.
    let root = unsafe { automation.ElementFromHandle(window) }?;
    // LibreOffice, whose window classes start with SAL, hangs on a request
    // for all its controls.
    let class = text(|buffer| unsafe { GetClassNameW(window, buffer) });
    // A Chromium application builds the tree of its pages only after the
    // first request of a UI Automation client. The read waits for it once,
    // so that its answer has the page. A read that is out of time sends no
    // request, so it does not count.
    let mut process = 0;
    unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
    if class.starts_with(CHROMIUM_CLASS)
        && !tree.is_full()
        && needs_tree_wait(process, Instant::now())
    {
        drop(whole_window(&automation, &root, tree));
        let left = tree.deadline().saturating_duration_since(Instant::now());
        thread::sleep(TREE_WAIT.min(left / 2));
    }
    let whole = match class.starts_with("SAL") {
        true => None,
        false => whole_window(&automation, &root, tree),
    };
    let mut walk = Walk {
        tree,
        level: match whole {
            Some(_) => None,
            None => Some(request(&automation, LEVEL, AutomationElementMode_Full)?),
        },
    };
    Ok(walk.children(whole.as_ref().unwrap_or(&root), 1))
}

/// A control and its children.
const LEVEL: TreeScope = TreeScope(TreeScope_Element.0 | TreeScope_Children.0);

/// A request for the properties that a node takes, of the controls in
/// `scope`. Objects of the mode without a link to the application hold
/// those properties and nothing else.
fn request(
    automation: &IUIAutomation2,
    scope: TreeScope,
    mode: AutomationElementMode,
) -> windows::core::Result<IUIAutomationCacheRequest> {
    unsafe {
        let request = automation.CreateCacheRequest()?;
        for property in [
            UIA_ControlTypePropertyId,
            UIA_NamePropertyId,
            UIA_BoundingRectanglePropertyId,
            UIA_IsEnabledPropertyId,
            UIA_IsOffscreenPropertyId,
            UIA_IsPasswordPropertyId,
            UIA_HasKeyboardFocusPropertyId,
            UIA_ValueValuePropertyId,
            UIA_ToggleToggleStatePropertyId,
            UIA_SelectionItemIsSelectedPropertyId,
        ] {
            request.AddProperty(property)?;
        }
        request.SetTreeScope(scope)?;
        request.SetTreeFilter(&automation.ControlViewCondition()?)?;
        request.SetAutomationElementMode(mode)?;
        Ok(request)
    }
}

/// The window with all its controls in the cache of the returned object,
/// from one request to the application. None when the application does
/// not give them: a large window can need more than the time it has.
fn whole_window(
    automation: &IUIAutomation2,
    root: &IUIAutomationElement,
    tree: &Tree,
) -> Option<IUIAutomationElement> {
    let request = request(automation, TreeScope_Subtree, AutomationElementMode_None).ok()?;
    // A fetch that starts after the time of the read holds the answer. The
    // walk level by level then ends the read at its first step.
    if tree.is_full() {
        return None;
    }
    let started = Instant::now();
    let mut cached = unsafe { root.BuildUpdatedCache(&request) };
    for _ in 1..FETCH_ATTEMPTS {
        if cached.is_ok() || started.elapsed() > FETCH_RETRY_WITHIN {
            break;
        }
        thread::sleep(FETCH_RETRY);
        if tree.is_full() {
            break;
        }
        cached = unsafe { root.BuildUpdatedCache(&request) };
    }
    cached
        .inspect_err(|error| eprintln!("ipkvm-os-services: accessibility: level by level: {error}"))
        .ok()
}

struct Walk<'a> {
    tree: &'a mut Tree,
    /// None for a walk of the cache that holds the whole window. Else the
    /// request that asks the application for one control and its
    /// children, for a window that did not give all its controls at once.
    level: Option<IUIAutomationCacheRequest>,
}

impl Walk<'_> {
    /// Walks the children of `parent` at `depth`. False when the walk must
    /// end: the tree is full, or the application stopped answering.
    fn children(&mut self, parent: &IUIAutomationElement, depth: usize) -> bool {
        let asked = match &self.level {
            None => None,
            Some(_) if self.tree.is_full() => return false,
            Some(level) => match unsafe { parent.BuildUpdatedCache(level) } {
                Ok(parent) => Some(parent),
                Err(_) => return false,
            },
        };
        // A control without children gives no list.
        let Ok(children) = (unsafe { asked.as_ref().unwrap_or(parent).GetCachedChildren() }) else {
            return true;
        };
        let count = unsafe { children.Length() }.unwrap_or(0);
        (0..count)
            .filter_map(|index| unsafe { children.GetElement(index) }.ok())
            .all(|child| self.control(&child, depth))
    }

    fn control(&mut self, element: &IUIAutomationElement, depth: usize) -> bool {
        let Some(node) = node(element, depth) else {
            return true;
        };
        match self.tree.element(node) {
            Next::End => false,
            Next::Children if depth < MAX_DEPTH => self.children(element, depth + 1),
            Next::Children | Next::Sibling => true,
        }
    }
}

/// The control as the tree takes it. None for a control to pass with all
/// that it holds: one that is scrolled out of view or collapsed, and a
/// scroll bar, which holds only its own buttons.
fn node(element: &IUIAutomationElement, depth: usize) -> Option<Node> {
    let role = role_name(unsafe { element.CachedControlType() }.ok()?);
    if flag(element, UIA_IsOffscreenPropertyId) == Some(true) || role == "ScrollBar" {
        return None;
    }
    let password = flag(element, UIA_IsPasswordPropertyId) == Some(true);
    let selected = flag(element, UIA_SelectionItemIsSelectedPropertyId) == Some(true);
    let toggled = number(element, UIA_ToggleToggleStatePropertyId) == Some(ToggleState_On.0);
    Some(Node {
        depth,
        bounds: unsafe { element.CachedBoundingRectangle() }
            .ok()
            .map(bounds_of),
        state: ElementState {
            focused: flag(element, UIA_HasKeyboardFocusPropertyId) == Some(true),
            disabled: flag(element, UIA_IsEnabledPropertyId) == Some(false),
            selected,
            checked: toggled || (role == "RadioButton" && selected),
            password,
        },
        interactive: OPERABLE.contains(&role),
        // The application says what is scrolled out of view.
        scrolls: false,
        role: role.to_owned(),
        name: unsafe { element.CachedName() }
            .map(|name| name.to_string())
            .unwrap_or_default(),
        // The text of an edit field, or the choice of a combo box.
        value: match password {
            true => String::new(),
            false => string(element, UIA_ValueValuePropertyId),
        },
    })
}

/// A cached property of the control. A control that does not have the
/// property gives a value of a type that none of the readers below takes.
fn property(element: &IUIAutomationElement, id: UIA_PROPERTY_ID) -> Option<VARIANT> {
    unsafe { element.GetCachedPropertyValueEx(id, true) }.ok()
}

fn flag(element: &IUIAutomationElement, id: UIA_PROPERTY_ID) -> Option<bool> {
    let value = property(element, id)?;
    let read = || unsafe { value.Anonymous.Anonymous.Anonymous.boolVal.as_bool() };
    (value.vt() == VT_BOOL).then(read)
}

fn number(element: &IUIAutomationElement, id: UIA_PROPERTY_ID) -> Option<i32> {
    let value = property(element, id)?;
    (value.vt() == VT_I4).then(|| unsafe { value.Anonymous.Anonymous.Anonymous.lVal })
}

fn string(element: &IUIAutomationElement, id: UIA_PROPERTY_ID) -> String {
    property(element, id)
        .filter(|value| value.vt() == VT_BSTR)
        .map(|value| unsafe { value.Anonymous.Anonymous.Anonymous.bstrVal.to_string() })
        .unwrap_or_default()
}

fn role_name(kind: UIA_CONTROLTYPE_ID) -> &'static str {
    usize::try_from(kind.0 - FIRST_ROLE)
        .ok()
        .and_then(|index| ROLES.get(index))
        .copied()
        .unwrap_or("Custom")
}

/// A window as the window manager lists it.
struct Listed {
    handle: HWND,
    bounds: Bounds,
    application: String,
    title: String,
}

/// The windows on screen, front to back.
fn windows_on_screen() -> Vec<Listed> {
    unsafe extern "system" fn collect(window: HWND, list: LPARAM) -> BOOL {
        let windows = unsafe { &mut *(list.0 as *mut Vec<Listed>) };
        windows.extend(listed(window));
        true.into()
    }
    let mut windows: Vec<Listed> = Vec::new();
    // The list holds what the enumeration reached, also when it fails.
    let _ = unsafe { EnumWindows(Some(collect), LPARAM(&raw mut windows as isize)) };
    windows
}

/// A window that the user sees as one: shown, not minimized, on this
/// virtual desktop, with a title, and not a tool window or the desktop.
fn listed(window: HWND) -> Option<Listed> {
    let shown = unsafe { IsWindowVisible(window).as_bool() && !IsIconic(window).as_bool() };
    let tool = unsafe { GetWindowLongW(window, GWL_EXSTYLE) } as u32 & WS_EX_TOOLWINDOW.0 != 0;
    if !shown || tool || is_cloaked(window) {
        return None;
    }
    let title = text(|buffer| unsafe { GetWindowTextW(window, buffer) });
    let class = text(|buffer| unsafe { GetClassNameW(window, buffer) });
    if title.is_empty() || class == "Progman" {
        return None;
    }
    let mut frame = RECT::default();
    unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut frame).cast(),
            size_of::<RECT>() as u32,
        )
    }
    .ok()?;
    Some(Listed {
        handle: window,
        bounds: bounds_of(frame),
        application: application(window),
        title,
    })
}

/// Windows hides a window on another virtual desktop, and the frame of a
/// suspended Store application, by cloaking it. Such a window still says
/// that it is visible.
fn is_cloaked(window: HWND) -> bool {
    let mut cloaked = 0_u32;
    let read = unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            size_of::<u32>() as u32,
        )
    };
    read.is_ok() && cloaked != 0
}

/// The name of the program that owns the window, without path and
/// extension.
fn application(window: HWND) -> String {
    let mut process = 0;
    unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
    let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process) })
    else {
        return String::new();
    };
    let mut path = [0_u16; 1024];
    let mut length = path.len() as u32;
    let read = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut length,
        )
    };
    let _ = unsafe { CloseHandle(handle) };
    if read.is_err() {
        return String::new();
    }
    let path = String::from_utf16_lossy(&path[..length as usize]);
    Path::new(&path)
        .file_stem()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The text that a Win32 call writes into a buffer and returns the length
/// of.
fn text(read: impl FnOnce(&mut [u16]) -> i32) -> String {
    let mut buffer = [0_u16; 512];
    let length = usize::try_from(read(&mut buffer)).unwrap_or(0);
    String::from_utf16_lossy(&buffer[..length.min(buffer.len())])
}

fn bounds_of(rect: RECT) -> Bounds {
    Bounds {
        x: rect.left,
        y: rect.top,
        width: rect.right.saturating_sub(rect.left),
        height: rect.bottom.saturating_sub(rect.top),
    }
}

/// The rectangle of a display in the coordinates of the controls: pixels,
/// because the program is aware of the DPI of each monitor.
pub fn display_bounds(display: &crate::video::display::Display) -> Result<Bounds, String> {
    let (x, y) = display.origin();
    Ok(Bounds {
        x,
        y,
        width: display.width() as i32,
        height: display.height() as i32,
    })
}
