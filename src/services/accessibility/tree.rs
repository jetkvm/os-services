//! What a read of the screen becomes on the wire. The platform walks the
//! windows and the controls of the focused window, and `Tree` keeps the
//! ones a reader can use: in view in the area that the KVM asked about, and
//! named or operable. The area cuts what the answer holds, and not the
//! walk: the platform still reads the controls outside it. The platform measures in its own units on its
//! desktop; the answer measures in the pixels of the KVM's picture of the
//! display.

use crate::protocol::{
    truncate_utf8, AccessibilityRecord, AccessibilityRequest, AccessibilityStatus,
    AccessibilityTree, ElementState, ScreenRect, ACCESSIBILITY_MAX_RECORD_BYTES,
    ACCESSIBILITY_MAX_ROLE, ACCESSIBILITY_MAX_TEXT,
};
use std::time::Instant;

/// Controls a read looks at, kept or not. A window with more, such as a
/// table with every cell as a control, is cut here.
const VISIT_LIMIT: usize = 20_000;
/// A desktop has fewer windows; more are helper surfaces that slipped
/// through the platform's filter.
const MAX_WINDOWS: usize = 64;

/// A rectangle in the coordinates of the platform's accessibility
/// interface: points on macOS and pixels on Windows, both from the top left
/// corner of the main display, and pixels of the X screen on Linux.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Bounds {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Bounds {
    /// The part of the rectangle inside `other`. None when there is none.
    /// An application can report any numbers, so the sums are wider than
    /// the fields.
    fn within(self, other: Bounds) -> Option<Bounds> {
        let span = |start: i32, length: i32, from: i32, size: i32| {
            let low = i64::from(start.max(from));
            let high =
                (i64::from(start) + i64::from(length)).min(i64::from(from) + i64::from(size));
            (high > low).then(|| (low as i32, (high - low) as i32))
        };
        let (x, width) = span(self.x, self.width, other.x, other.width)?;
        let (y, height) = span(self.y, self.height, other.y, other.height)?;
        Some(Bounds {
            x,
            y,
            width,
            height,
        })
    }
}

/// A window as the platform lists it, front to back.
pub struct Window {
    pub focused: bool,
    pub bounds: Bounds,
    pub application: String,
    pub title: String,
}

/// A control as the platform's walk meets it, parents before children.
pub struct Node {
    /// One for a child of the window, one more per level.
    pub depth: usize,
    pub bounds: Option<Bounds>,
    pub state: ElementState,
    /// The user can operate the control: press it, type in it, select it.
    pub interactive: bool,
    /// The control shows a part of its content, as a scroll area does:
    /// what is outside its rectangle is not on screen.
    pub scrolls: bool,
    pub role: String,
    pub name: String,
    pub value: String,
}

/// Where the walk goes after a control.
#[derive(Debug, Eq, PartialEq)]
pub enum Next {
    /// To the children of the control.
    Children,
    /// Past the children: they are scrolled out of view, or they are the
    /// parts of a secret.
    Sibling,
    /// Nowhere: the tree takes no more.
    End,
}

/// Why a read gave no tree.
pub enum Unread {
    /// The OS does not let this program read other applications. Windows
    /// and Linux have no such permission.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Denied,
    Failed(String),
}

/// The records of one read.
pub struct Tree {
    display: Bounds,
    /// The size of the KVM's picture of the display.
    picture: (i64, i64),
    /// The part of the picture that the request is about.
    area: ScreenRect,
    limit: usize,
    deadline: Instant,
    records: Vec<AccessibilityRecord>,
    /// The kept controls above the next node: the depth the platform gave
    /// each one, and its name.
    path: Vec<(usize, String)>,
    /// The scroll areas above the next node, each with the depth the
    /// platform gave it and the part of it that is in view. The area of
    /// the request is not one of them: a control outside the area can hold
    /// a control inside it, as a page holds a dialog that floats.
    views: Vec<(usize, Bounds)>,
    windows: usize,
    elements: usize,
    visited: usize,
    truncated: bool,
}

impl Tree {
    /// A tree for `request` of what `display` shows, read until `deadline`.
    pub fn new(display: Bounds, request: &AccessibilityRequest, deadline: Instant) -> Self {
        Self {
            display,
            picture: (request.picture.0.into(), request.picture.1.into()),
            area: request.area.unwrap_or(ScreenRect {
                x: 0,
                y: 0,
                width: request.picture.0,
                height: request.picture.1,
            }),
            limit: request.max_elements.into(),
            deadline,
            records: Vec::new(),
            path: Vec::new(),
            views: Vec::new(),
            windows: 0,
            elements: 0,
            visited: 0,
            truncated: false,
        }
    }

    /// The part of `bounds` that the request is about, in the pixels of the
    /// picture: each pixel of the area that the part touches. None when no
    /// part is on the display and in the area.
    fn in_picture(&self, bounds: Bounds) -> Option<ScreenRect> {
        let part = bounds.within(self.display)?;
        // The pixels of `from` that the units from `start` touch, where
        // `picture` pixels show the `size` units of the display.
        let span = |(start, length): (i32, i32), size: i32, picture: i64, from: (u16, u16)| {
            let (start, size) = (i64::from(start), i64::from(size));
            let low = (start * picture / size).max(from.0.into());
            let high = ((start + i64::from(length)) * picture + size - 1) / size;
            let high = high.min(i64::from(from.0) + i64::from(from.1));
            (low < high).then(|| (low as u16, (high - low) as u16))
        };
        let (display, area) = (self.display, self.area);
        let (x, width) = span(
            (part.x - display.x, part.width),
            display.width,
            self.picture.0,
            (area.x, area.width),
        )?;
        let (y, height) = span(
            (part.y - display.y, part.height),
            display.height,
            self.picture.1,
            (area.y, area.height),
        )?;
        Some(ScreenRect {
            x,
            y,
            width,
            height,
        })
    }

    /// Adds a window, if a part of it is on the display and in the area.
    pub fn window(&mut self, window: Window) {
        let Some(rect) = self.in_picture(window.bounds) else {
            return;
        };
        if self.windows == MAX_WINDOWS {
            return;
        }
        self.windows += 1;
        self.records.push(AccessibilityRecord::Window {
            focused: window.focused,
            rect,
            application: shortened(window.application, ACCESSIBILITY_MAX_ROLE),
            title: shortened(window.title, ACCESSIBILITY_MAX_TEXT),
        });
    }

    /// Takes the next control of the walk. It keeps a control that is in
    /// view in the area and that has a name or a value, or that the user
    /// can operate. A text that only repeats the name of the control around
    /// it is left out.
    pub fn element(&mut self, node: Node) -> Next {
        if self.is_full() {
            self.truncated = true;
            return Next::End;
        }
        self.visited += 1;
        self.path.retain(|(depth, _)| *depth < node.depth);
        self.views.retain(|(depth, _)| *depth < node.depth);
        let Some(visible) = self.visible(&node) else {
            return Next::Sibling;
        };
        // Some toolkits give the text of a field again in controls below
        // it, so nothing below a password field is read.
        let below = match node.state.password {
            true => Next::Sibling,
            false => Next::Children,
        };
        let Some(rect) = visible.and_then(|bounds| self.in_picture(bounds)) else {
            return below;
        };
        let name = shortened(node.name, ACCESSIBILITY_MAX_TEXT);
        let value = match node.state.password {
            true => String::new(),
            false => shortened(node.value, ACCESSIBILITY_MAX_TEXT),
        };
        let repeats = value.is_empty() && self.path.last().is_some_and(|(_, above)| *above == name);
        let described = !name.is_empty() || !value.is_empty();
        if !node.interactive && (!described || repeats) {
            return below;
        }
        self.path.push((node.depth, name.clone()));
        self.elements += 1;
        self.records.push(AccessibilityRecord::Element {
            depth: self.path.len().min(usize::from(u8::MAX)) as u8,
            state: node.state,
            rect,
            role: shortened(node.role, ACCESSIBILITY_MAX_ROLE),
            name,
            value,
        });
        below
    }

    /// The part of the control that the scroll areas around it show, or no
    /// part for a control without a rectangle. None when the control is
    /// scrolled out of view, with all that it holds. A control without a
    /// size says nothing about its children, so it is never scrolled out.
    fn visible(&mut self, node: &Node) -> Option<Option<Bounds>> {
        let visible = match (node.bounds, self.views.last()) {
            (Some(bounds), Some((_, view))) => bounds.within(*view),
            (bounds, _) => bounds,
        };
        let sized = node
            .bounds
            .is_some_and(|bounds| bounds.width > 0 && bounds.height > 0);
        if sized && visible.is_none() {
            return None;
        }
        if let (true, Some(view)) = (node.scrolls, visible) {
            self.views.push((node.depth, view));
        }
        Some(visible)
    }

    /// The tree has its limit of controls, or the read is out of time.
    /// The platform asks before a slow step.
    pub fn is_full(&self) -> bool {
        self.elements == self.limit
            || self.visited == VISIT_LIMIT
            || Instant::now() >= self.deadline
    }

    /// When the read must end.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    /// The read ended before the walk did.
    pub fn cut_short(&mut self) {
        self.truncated = true;
    }

    pub fn counts(&self) -> (usize, usize) {
        (self.windows, self.elements)
    }

    /// The answer to the request: as many messages as the records need.
    pub fn into_messages(self, request_id: u32) -> Vec<AccessibilityTree> {
        let mut messages = vec![Vec::new()];
        let mut bytes = 0;
        for record in self.records {
            let length = record.encoded_len();
            if bytes + length > ACCESSIBILITY_MAX_RECORD_BYTES {
                messages.push(Vec::new());
                bytes = 0;
            }
            bytes += length;
            messages.last_mut().expect("one message").push(record);
        }
        let last = messages.len() - 1;
        messages
            .into_iter()
            .enumerate()
            .map(|(index, records)| AccessibilityTree {
                request_id,
                status: AccessibilityStatus::Ok,
                more: index != last,
                truncated: self.truncated,
                records,
            })
            .collect()
    }
}

/// `text` without the white space around it, cut to `limit` bytes.
fn shortened(text: String, limit: usize) -> String {
    let trimmed = text.trim();
    if trimmed.len() == text.len() && text.len() <= limit {
        return text;
    }
    truncate_utf8(trimmed, limit).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const DISPLAY: Bounds = Bounds {
        x: 1920,
        y: 0,
        width: 1280,
        height: 720,
    };

    /// A request for all of a picture that has the size of the display.
    fn request(max_elements: u16) -> AccessibilityRequest {
        AccessibilityRequest {
            request_id: 1,
            kvm_display: false,
            picture: (1280, 720),
            area: None,
            max_elements,
            time_limit_ms: 0,
        }
    }

    fn tree(limit: u16) -> Tree {
        let deadline = Instant::now() + Duration::from_secs(60);
        Tree::new(DISPLAY, &request(limit), deadline)
    }

    fn at(x: i32, y: i32, width: i32, height: i32) -> Option<Bounds> {
        Some(Bounds {
            x,
            y,
            width,
            height,
        })
    }

    fn node(depth: usize, role: &str, name: &str, interactive: bool) -> Node {
        Node {
            depth,
            bounds: at(2000, 100, 50, 20),
            state: ElementState::default(),
            interactive,
            scrolls: false,
            role: role.into(),
            name: name.into(),
            value: String::new(),
        }
    }

    fn elements(tree: Tree) -> Vec<(u8, ScreenRect, String, String, String)> {
        tree.into_messages(1)
            .into_iter()
            .flat_map(|message| message.records)
            .filter_map(|record| match record {
                AccessibilityRecord::Element {
                    depth,
                    rect,
                    role,
                    name,
                    value,
                    ..
                } => Some((depth, rect, role, name, value)),
                AccessibilityRecord::Window { .. } => None,
            })
            .collect()
    }

    /// The elements of the answer as depth, role and name.
    fn rows(tree: Tree) -> Vec<(u8, String, String)> {
        elements(tree)
            .into_iter()
            .map(|(depth, _, role, name, _)| (depth, role, name))
            .collect()
    }

    fn row(depth: u8, role: &str, name: &str) -> (u8, String, String) {
        (depth, role.into(), name.into())
    }

    #[test]
    fn a_rectangle_is_cut_to_the_display_and_measured_from_its_corner() {
        let tree = tree(1);
        let rect = |x, y, width, height| tree.in_picture(at(x, y, width, height).unwrap());
        let on_display = |x, y, width, height| {
            Some(ScreenRect {
                x,
                y,
                width,
                height,
            })
        };
        assert_eq!(rect(2000, 100, 50, 20), on_display(80, 100, 50, 20));
        // Half on the display to its left, and past the bottom right corner.
        assert_eq!(rect(1900, -10, 40, 30), on_display(0, 0, 20, 20));
        assert_eq!(rect(3190, 710, 100, 100), on_display(1270, 710, 10, 10));
        // On the other display, touching the edge, and without a size.
        assert_eq!(rect(100, 100, 50, 20), None);
        assert_eq!(rect(1870, 100, 50, 20), None);
        assert_eq!(rect(2000, 100, 0, 20), None);
        // Numbers an application made up.
        assert_eq!(rect(i32::MIN, i32::MIN, 10, 10), None);
        assert_eq!(rect(i32::MAX, 0, i32::MAX, 10), None);
        assert_eq!(rect(i32::MIN, 0, i32::MAX, 10), None);
    }

    #[test]
    fn a_container_without_a_name_gives_its_depth_to_its_children() {
        let mut tree = tree(100);
        for node in [
            node(1, "toolbar", "", false),
            node(2, "group", "", false),
            node(3, "button", "Back", true),
            node(4, "text", "Back", false),
            node(3, "button", "", true),
            node(1, "list", "Files", false),
            node(2, "group", "", false),
            node(3, "text", "notes.txt", false),
        ] {
            assert_eq!(tree.element(node), Next::Children);
        }
        assert_eq!(
            rows(tree),
            [
                row(1, "button", "Back"),
                row(1, "button", ""),
                row(1, "list", "Files"),
                row(2, "text", "notes.txt"),
            ]
        );
    }

    #[test]
    fn a_control_off_the_display_is_left_out_and_its_children_are_not() {
        // A request for all of the picture, without an area and with the
        // area that is all of it.
        let whole = ScreenRect {
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
        };
        for area in [None, Some(whole)] {
            let request = AccessibilityRequest {
                area,
                ..request(100)
            };
            let deadline = Instant::now() + Duration::from_secs(60);
            let mut tree = Tree::new(DISPLAY, &request, deadline);
            let mut list = node(1, "list", "Mail", false);
            list.bounds = at(0, 0, 500, 500);
            let mut hidden = node(2, "row", "Old", true);
            hidden.bounds = None;
            for node in [list, node(2, "row", "New", true), hidden] {
                assert_eq!(tree.element(node), Next::Children);
            }
            assert_eq!(rows(tree), [row(1, "row", "New")]);
        }
    }

    #[test]
    fn what_a_scroll_area_scrolled_out_of_view_is_left_out_with_its_children() {
        let mut tree = tree(100);
        let placed = |depth, name: &str, y, height| {
            let mut node = node(depth, "row", name, !name.is_empty());
            node.bounds = at(2000, y, 300, height);
            node
        };
        let mut area = placed(1, "", 100, 100);
        area.scrolls = true;
        assert_eq!(tree.element(area), Next::Children);
        assert_eq!(tree.element(placed(2, "above", 40, 40)), Next::Sibling);
        for node in [
            placed(2, "half", 180, 40),
            // A group that reports no size holds a row that is in view.
            placed(2, "", 0, 0),
            placed(3, "inside", 120, 40),
            // After the scroll area, its rectangle cuts nothing.
            placed(1, "after", 300, 30),
        ] {
            assert_eq!(tree.element(node), Next::Children);
        }
        let rects: Vec<(String, u16, u16)> = elements(tree)
            .into_iter()
            .map(|(_, rect, _, name, _)| (name, rect.y, rect.height))
            .collect();
        assert_eq!(
            rects,
            [
                ("half".to_owned(), 180, 20),
                ("inside".to_owned(), 120, 40),
                ("after".to_owned(), 300, 30),
            ]
        );
    }

    #[test]
    fn an_answer_is_in_the_pixels_of_the_picture_and_holds_only_its_area() {
        // The picture is half the size of the display. The area is its
        // right half: on the desktop, from 2560 to 3200.
        let request = AccessibilityRequest {
            picture: (640, 360),
            area: Some(ScreenRect {
                x: 320,
                y: 0,
                width: 320,
                height: 360,
            }),
            ..request(100)
        };
        let mut tree = Tree::new(DISPLAY, &request, Instant::now() + Duration::from_secs(60));
        let placed = |depth, name: &str, x, width| {
            let mut node = node(depth, "button", name, true);
            node.bounds = at(x, 101, width, 21);
            node
        };
        for (x, title) in [(2000, "left"), (2500, "across")] {
            tree.window(Window {
                focused: false,
                bounds: at(x, 0, 100, 100).unwrap(),
                application: String::new(),
                title: title.into(),
            });
        }
        // A group outside the area is left out, and the button that floats
        // out of it into the area is not.
        assert_eq!(
            tree.element(placed(1, "outside", 2000, 400)),
            Next::Children
        );
        assert_eq!(tree.element(placed(2, "floats", 2620, 20)), Next::Children);
        assert_eq!(tree.element(placed(1, "across", 2500, 100)), Next::Children);
        assert_eq!(tree.element(placed(1, "inside", 2601, 31)), Next::Children);
        let rect = |x, y, width, height| ScreenRect {
            x,
            y,
            width,
            height,
        };
        let records: Vec<(String, ScreenRect)> = tree
            .into_messages(1)
            .remove(0)
            .records
            .into_iter()
            .map(|record| match record {
                AccessibilityRecord::Window { title, rect, .. } => (title, rect),
                AccessibilityRecord::Element { name, rect, .. } => (name, rect),
            })
            .collect();
        assert_eq!(
            records,
            [
                ("across".to_owned(), rect(320, 0, 20, 50)),
                // Rows 101 to 121 of the desktop touch rows 50 to 60 of the
                // picture.
                ("floats".to_owned(), rect(350, 50, 10, 11)),
                ("across".to_owned(), rect(320, 50, 20, 11)),
                ("inside".to_owned(), rect(340, 50, 16, 11)),
            ]
        );
    }

    #[test]
    fn a_rectangle_stays_in_its_area_when_the_scale_is_not_whole() {
        // Three pixels show four units of the desktop. The unit 1 touches
        // the pixels 0 and 1, and the area is the pixel 1,1 alone.
        let area = ScreenRect {
            x: 1,
            y: 1,
            width: 1,
            height: 1,
        };
        let request = AccessibilityRequest {
            picture: (960, 540),
            area: Some(area),
            ..request(100)
        };
        let tree = Tree::new(DISPLAY, &request, Instant::now());
        assert_eq!(tree.in_picture(at(1921, 1, 1, 1).unwrap()), Some(area));
        assert_eq!(tree.in_picture(at(1920, 0, 1, 1).unwrap()), None);
    }

    #[test]
    fn a_password_never_leaves_and_a_long_text_is_cut() {
        let mut tree = tree(100);
        let mut secret = node(1, "field", "Password", true);
        secret.state.password = true;
        secret.value = "hunter2".into();
        let mut long = node(1, "text", "", false);
        long.value = format!("  {}  ", "é".repeat(200));
        assert_eq!(tree.element(secret), Next::Sibling);
        assert_eq!(tree.element(long), Next::Children);
        let values: Vec<String> = elements(tree)
            .into_iter()
            .map(|(.., value)| value)
            .collect();
        assert_eq!(values, [String::new(), "é".repeat(128)]);
    }

    #[test]
    fn the_walk_ends_at_the_limit_and_the_answer_says_so() {
        let mut tree = tree(2);
        for (name, interactive) in [("a", true), ("", false), ("b", true)] {
            assert_eq!(
                tree.element(node(1, "button", name, interactive)),
                Next::Children
            );
        }
        assert_eq!(tree.element(node(1, "button", "c", true)), Next::End);
        let messages = tree.into_messages(1);
        assert!(messages[0].truncated);
        assert_eq!(messages[0].records.len(), 2);

        let mut late = Tree::new(DISPLAY, &request(100), Instant::now());
        assert_eq!(late.element(node(1, "button", "a", true)), Next::End);
        assert!(late.into_messages(1)[0].truncated);
    }

    #[test]
    fn windows_off_the_display_are_not_listed() {
        let mut tree = tree(100);
        for (x, title) in [(2000, "here"), (100, "elsewhere")] {
            tree.window(Window {
                focused: x == 2000,
                bounds: at(x, 50, 400, 300).unwrap(),
                application: "Editor".into(),
                title: title.into(),
            });
        }
        let messages = tree.into_messages(4);
        assert_eq!(messages.len(), 1);
        assert!(!messages[0].more && !messages[0].truncated);
        assert_eq!(
            messages[0].records,
            [AccessibilityRecord::Window {
                focused: true,
                rect: ScreenRect {
                    x: 80,
                    y: 50,
                    width: 400,
                    height: 300
                },
                application: "Editor".into(),
                title: "here".into(),
            }]
        );
    }

    #[test]
    fn an_answer_is_split_so_that_each_message_fits() {
        let mut tree = tree(1000);
        for index in 0..400 {
            let mut node = node(1, "text", &format!("{index:0>256}"), false);
            node.value = "v".repeat(256);
            assert_eq!(tree.element(node), Next::Children);
        }
        let messages = tree.into_messages(9);
        assert!(messages.len() > 1);
        let (last, rest) = messages.split_last().unwrap();
        assert!(rest.iter().all(|message| message.more) && !last.more);
        for message in &messages {
            // The message is not larger than a control message can be.
            let reply = crate::protocol::ServiceReply::Accessibility(message.clone());
            let encoded = crate::protocol::codec::service_reply(&reply).unwrap();
            assert!(encoded.encode().is_ok());
        }
        let names: Vec<String> = messages
            .into_iter()
            .flat_map(|message| message.records)
            .map(|record| match record {
                AccessibilityRecord::Element { name, .. } => name,
                AccessibilityRecord::Window { .. } => unreachable!(),
            })
            .collect();
        assert_eq!(names.len(), 400);
        assert!(names.windows(2).all(|pair| pair[0] < pair[1]));
    }
}
