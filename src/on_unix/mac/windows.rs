//! Asks macOS which windows are open.

use objc2::rc::autoreleasepool;
use objc2_app_kit::NSWorkspace;
use objc2_core_foundation::{
    CFArray, CFDictionary, CFNumber, CFRetained, CFString, CFType, CGRect,
};
use objc2_core_graphics::{
    CGRectMakeWithDictionaryRepresentation, CGWindowListCopyWindowInfo, CGWindowListOption,
    kCGNullWindowID, kCGWindowAlpha, kCGWindowBounds, kCGWindowLayer, kCGWindowName,
    kCGWindowOwnerName, kCGWindowOwnerPID,
};

use super::{main_monitor, point};
use crate::protocol::Position;

/// The Dock, the menu bar and its icons lie on this layer and above. A password
/// manager's icon is always there, and shows nothing.
const DOCK: i64 = 20;
/// Programs keep tiny helper windows around, which nobody sees.
const SMALLEST: f64 = 40.;

pub struct Window {
    pub process: u32,
    /// Its title, and the name of its program.
    pub names: Vec<String>,
    /// 0 for normal windows. Those that float above others have more.
    layer: i64,
    area: CGRect,
}

pub fn are_known() -> bool {
    true
}

/// All windows except minimised ones and those on other desktops, from front to back.
pub fn on_screen() -> Vec<Window> {
    let which = CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements;
    autoreleasepool(|_| {
        let Some(list) = CGWindowListCopyWindowInfo(which, kCGNullWindowID) else {
            return Vec::new();
        };
        type Info = CFDictionary<CFString, CFType>;
        let list = unsafe { CFRetained::cast_unchecked::<CFArray<Info>>(list) };
        list.iter().filter_map(|info| describe(&info)).collect()
    })
}

fn describe(info: &CFDictionary<CFString, CFType>) -> Option<Window> {
    let number = |key: &CFString| info.get(key)?.downcast_ref::<CFNumber>()?.as_f64();
    // Titles are missing until the user lets popdesk see the screen.
    let text = |key: &CFString| Some(info.get(key)?.downcast_ref::<CFString>()?.to_string());
    let (layer, alpha, process, bounds) = unsafe {
        (
            number(kCGWindowLayer)? as i64,
            number(kCGWindowAlpha)?,
            number(kCGWindowOwnerPID)? as u32,
            info.get(kCGWindowBounds)?,
        )
    };
    let mut area = CGRect::default();
    let bounds = bounds.downcast_ref::<CFDictionary>();
    let known = unsafe { CGRectMakeWithDictionaryRepresentation(bounds, &mut area) };
    let is_visible = known
        && (0..DOCK).contains(&layer)
        && alpha > 0.
        && area.size.width.min(area.size.height) >= SMALLEST;
    is_visible.then(|| Window {
        process,
        names: unsafe { [text(kCGWindowName), text(kCGWindowOwnerName)] }
            .into_iter()
            .flatten()
            .collect(),
        layer,
        area,
    })
}

pub fn process_at(at: Position) -> Option<u32> {
    let at = point(main_monitor(), at);
    // What floats above the others may let clicks through, so it doesn't count.
    on_screen()
        .iter()
        .find(|window| {
            let (from, size) = (window.area.origin, window.area.size);
            window.layer == 0
                && (from.x..from.x + size.width).contains(&at.x)
                && (from.y..from.y + size.height).contains(&at.y)
        })
        .map(|window| window.process)
}

pub fn active_process() -> Option<u32> {
    autoreleasepool(|_| {
        let program = NSWorkspace::sharedWorkspace().frontmostApplication()?;
        u32::try_from(program.processIdentifier()).ok()
    })
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::on_unix::viewer::is_window;

    /// The place of the picture window's inside: left, top, width and height.
    pub fn picture_window() -> (i32, i32, u32, u32) {
        let area = on_screen()
            .into_iter()
            .find(|window| is_window(window.process) && window.layer == 0)
            .expect("the window is open")
            .area;
        // The title bar isn't part of the picture. Its height depends on the version.
        let title = TITLE_BAR;
        (
            area.origin.x as i32,
            area.origin.y as i32 + title,
            area.size.width as u32,
            area.size.height as u32 - title as u32,
        )
    }

    const TITLE_BAR: i32 = 28;
}
