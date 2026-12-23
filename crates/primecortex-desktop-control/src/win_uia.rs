//! Text of the control under a point, through UI Automation.
//!
//! The gate asks for the name of the button or field the step would
//! land on, so a step that sends, deletes, buys or changes security
//! settings can be recognised from the control itself. Automation is
//! best-effort: every failure returns `None` and the caller falls
//! back to the model's own declaration only.

use windows::Win32::Foundation::POINT as WPoint;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation, IUIAutomationElement};

/// Name of one element; empty becomes `None`.
fn name_of(element: &IUIAutomationElement) -> Option<String> {
    // SAFETY: plain getter on a live element.
    let name = unsafe { element.CurrentName() }.ok()?;
    let text = name.to_string();
    (!text.trim().is_empty()).then_some(text)
}

/// The automation object, created per lookup instead of being kept
/// (COM apartment rules make a shared one awkward).
fn automation() -> Option<IUIAutomation> {
    // SAFETY: initializes COM on this thread if needed (a repeated
    // call is harmless) and creates the in-process automation server.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
    }
    .ok()
}

/// The control under the physical pixel.
pub(crate) fn control_text_at(pixel: (i32, i32)) -> Option<String> {
    let auto = automation()?;
    // SAFETY: plain POINT value; the returned element is owned.
    let element = unsafe {
        auto.ElementFromPoint(WPoint {
            x: pixel.0,
            y: pixel.1,
        })
    }
    .ok()?;
    name_of(&element)
}

/// The focused control.
pub(crate) fn focused_control_text() -> Option<String> {
    let auto = automation()?;
    // SAFETY: plain getter on the automation object.
    let element = unsafe { auto.GetFocusedElement() }.ok()?;
    name_of(&element)
}
