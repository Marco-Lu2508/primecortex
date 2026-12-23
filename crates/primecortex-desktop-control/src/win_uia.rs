//! Names and text of other programs' controls, through UI Automation.
//!
//! Every lookup runs on its own thread with a time limit: a program
//! that hangs answers never, and it must not take this one with it.

use std::sync::mpsc;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationTextPattern,
    IUIAutomationTreeWalker, IUIAutomationValuePattern, UIA_DocumentControlTypeId,
    UIA_EditControlTypeId, UIA_TextPatternId, UIA_ValuePatternId,
};

const LOOKUP: Duration = Duration::from_millis(400);

/// Run `f` with UI Automation on a fresh thread; `None` after `limit`.
fn with_automation<T: Send + 'static>(
    limit: Duration,
    f: impl FnOnce(&IUIAutomation) -> Option<T> + Send + 'static,
) -> Option<T> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        // SAFETY: COM is set up for this thread alone and torn down after
        // every interface made here is gone.
        unsafe {
            if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
                return;
            }
            let result = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                .ok()
                .and_then(|automation: IUIAutomation| f(&automation));
            let _ = tx.send(result);
            CoUninitialize();
        }
    });
    rx.recv_timeout(limit).ok().flatten()
}

fn name_of(element: &IUIAutomationElement) -> Option<String> {
    // SAFETY: getter on a live element.
    let name = unsafe { element.CurrentName() }.ok()?.to_string();
    (!name.trim().is_empty()).then_some(name)
}

/// Name of the control under the physical pixel.
pub(crate) fn control_text_at((x, y): (i32, i32)) -> Option<String> {
    with_automation(LOOKUP, move |automation| {
        // SAFETY: plain call; the element is owned.
        let element = unsafe { automation.ElementFromPoint(POINT { x, y }) }.ok()?;
        name_of(&element)
    })
}

/// Name of the control with the keyboard focus.
pub(crate) fn focused_control_text() -> Option<String> {
    with_automation(LOOKUP, |automation| {
        // SAFETY: plain call; the element is owned.
        name_of(&unsafe { automation.GetFocusedElement() }.ok()?)
    })
}

/// Readable text of a window, without password fields.
pub(crate) fn window_text(window: isize, max_chars: usize, limit: Duration) -> String {
    let deadline = Instant::now() + limit;
    let read = move |automation: &IUIAutomation| {
        // SAFETY: a stale handle only makes the calls fail.
        let (root, walker) = unsafe {
            (
                automation.ElementFromHandle(HWND(window as *mut _)).ok()?,
                automation.ControlViewWalker().ok()?,
            )
        };
        let mut text = Text {
            lines: Vec::new(),
            left: max_chars,
            deadline,
        };
        text.collect(&walker, &root, 0);
        Some(text.lines.join("\n"))
    };
    // A little more than the deadline, which the walk itself keeps.
    with_automation(limit + Duration::from_millis(500), read).unwrap_or_default()
}

struct Text {
    lines: Vec<String>,
    left: usize,
    deadline: Instant,
}

impl Text {
    fn push(&mut self, text: &str) {
        let text = text.trim();
        if text.is_empty() || self.lines.last().is_some_and(|l| l == text) {
            return;
        }
        let taken: String = text.chars().take(self.left).collect();
        self.left -= taken.chars().count();
        self.lines.push(taken);
    }

    fn collect(
        &mut self,
        walker: &IUIAutomationTreeWalker,
        element: &IUIAutomationElement,
        depth: u32,
    ) {
        if self.left == 0 || depth > 60 || Instant::now() > self.deadline {
            return;
        }
        // SAFETY: getters on live elements; failures end the branch.
        unsafe {
            if element.CurrentIsPassword().is_ok_and(|p| p.as_bool()) {
                return;
            }
            let kind = element.CurrentControlType().unwrap_or_default();
            if kind == UIA_DocumentControlTypeId || kind == UIA_EditControlTypeId {
                let whole = element
                    .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
                    .and_then(|p| p.DocumentRange())
                    .and_then(|r| r.GetText(self.left as i32))
                    .or_else(|_| {
                        element
                            .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                            .and_then(|p| p.CurrentValue())
                    });
                if let Ok(text) = whole
                    && !text.is_empty()
                {
                    // It holds the text of everything below it.
                    return self.push(&text.to_string());
                }
            }
            if let Some(name) = name_of(element) {
                self.push(&name);
            }
            let mut child = walker.GetFirstChildElement(element);
            while let Ok(c) = child {
                self.collect(walker, &c, depth + 1);
                if self.left == 0 || Instant::now() > self.deadline {
                    return;
                }
                child = walker.GetNextSiblingElement(&c);
            }
        }
    }
}
