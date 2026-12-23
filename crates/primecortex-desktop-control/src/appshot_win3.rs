//! Text walk of the Appshot Windows backend; see `appshot_win.rs`.

use super::appshot_win::*;

pub(crate) fn collect_text(root: *mut c_void, deadline: Instant) -> String {
    let mut out = String::new();
    let mut visited = 0usize;
    walk(root, deadline, &mut visited, &mut out);
    out
}

pub(crate) fn walk(element: *mut c_void, deadline: Instant, visited: &mut usize, out: &mut String) {
    if element.is_null() || *visited >= APPSHOT_MAX_NODES || Instant::now() > deadline {
        return;
    }
    *visited += 1;
    if out.chars().count() >= MAX_APPSHOT_TEXT_CHARS {
        return;
    }
    let is_password = prop_bool(element, UIA_IsPasswordPropertyId) == Some(true);
    let control_type = prop_int(element, UIA_ControlTypePropertyId);
    if !is_password {
        // Text pattern first (documents, labels), then the name.
        if let Some(doc) = pattern_text(element, UIA_TextPatternId) {
            push_line(out, &doc);
        } else if control_type == Some(UIA_EditControlTypeId) {
            if let Some(value) = pattern_text(element, UIA_ValuePatternId) {
                push_line(out, &value);
            }
        } else if let Some(name) = prop_string(element, UIA_NamePropertyId)
            && !name.trim().is_empty()
        {
            push_line(out, &name);
        }
    }
    // Children via FindAll(Descendants) is wide; instead walk the
    // element's children through the element itself when it is the
    // root, and rely on pattern text elsewhere. For subtrees we
    // recurse with FindAll on each node, capped by `visited`.
    for child in children(element) {
        walk(child, deadline, visited, out);
        release(child);
        if *visited >= APPSHOT_MAX_NODES || Instant::now() > deadline {
            break;
        }
    }
}

pub(crate) fn push_line(out: &mut String, text: &str) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    if out.chars().count() + trimmed.chars().count() + 1 > MAX_APPSHOT_TEXT_CHARS {
        return;
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(trimmed);
}

/// Children of `element` as raw `IUIAutomationElement` pointers the
/// caller must release. Empty when the query fails.
pub(crate) fn children(element: *mut c_void) -> Vec<*mut c_void> {
    // FindAll is vtable slot 6 on IUIAutomationElement.
    type FindAllFn =
        unsafe extern "system" fn(*mut c_void, i32, *mut c_void, *mut *mut c_void) -> i32;
    // SAFETY: slot 7 is FindAll; the condition is a true condition
    // built by the caller-visible helper below via a static.
    let find_all: FindAllFn =
        unsafe { std::mem::transmute(*(element as *const *const usize).offset(6)) };
    let condition = true_condition();
    if condition.is_null() {
        return Vec::new();
    }
    let mut array: *mut c_void = std::ptr::null_mut();
    // SAFETY: `condition` is a live condition; `array` is set by the call.
    let hr = unsafe { find_all(element, TreeScope_Descendants, condition, &raw mut array) };
    release(condition);
    if hr as u32 >= 0x8000_0000 || array.is_null() {
        return Vec::new();
    }
    // Length is slot 3 on IUIAutomationElementArray; GetElement slot 4.
    type LenFn = unsafe extern "system" fn(*mut c_void, *mut i32) -> i32;
    type GetFn = unsafe extern "system" fn(*mut c_void, i32, *mut *mut c_void) -> i32;
    // SAFETY: `array` is a live element array from FindAll.
    let len_fn: LenFn = unsafe { std::mem::transmute(*(array as *const *const usize).offset(3)) };
    let get_fn: GetFn = unsafe { std::mem::transmute(*(array as *const *const usize).offset(4)) };
    let mut len: i32 = 0;
    // SAFETY: `len` outlives the call.
    let hr_len = unsafe { len_fn(array, &raw mut len) };
    let mut items = Vec::new();
    if (hr_len as u32) < 0x8000_0000 {
        for i in 0..len.min(APPSHOT_MAX_NODES as i32) {
            let mut el: *mut c_void = std::ptr::null_mut();
            // SAFETY: `el` is set by the call on success.
            if (unsafe { get_fn(array, i, &raw mut el) } as u32) < 0x8000_0000 && !el.is_null() {
                items.push(el);
            }
        }
    }
    release(array);
    items
}

pub(crate) fn true_condition() -> *mut c_void {
    // IUIAutomation::CreateTrueCondition is slot 21; build it from a
    // fresh automation object each time (cheap and leak-free via
    // Release). Thread-local would be faster but needs statics.
    let mut automation: *mut c_void = std::ptr::null_mut();
    // SAFETY: CoCreateInstance writes `automation` on success.
    let hr = unsafe {
        CoCreateInstance(
            &CUIAutomation,
            std::ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_IUIAUTOMATION,
            &raw mut automation,
        )
    };
    if hr as u32 >= 0x8000_0000 || automation.is_null() {
        return std::ptr::null_mut();
    }
    type CreateTrueFn = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32;
    // SAFETY: slot 21 is CreateTrueCondition on IUIAutomation.
    let create_true: CreateTrueFn =
        unsafe { std::mem::transmute(*(automation as *const *const usize).offset(21)) };
    let mut cond: *mut c_void = std::ptr::null_mut();
    // SAFETY: `cond` is set by the call on success.
    let hr2 = unsafe { create_true(automation, &raw mut cond) };
    release(automation);
    if hr2 as u32 >= 0x8000_0000 {
        return std::ptr::null_mut();
    }
    cond
}

/// Document text through a pattern's DocumentRange().GetText, or a
/// value pattern's CurrentValue for edit controls routed here.
pub(crate) fn pattern_text(element: *mut c_void, pattern_id: i32) -> Option<String> {
    // GetCurrentPattern is slot 16 on IUIAutomationElement.
    type GetPatternFn = unsafe extern "system" fn(*mut c_void, i32, *mut *mut c_void) -> i32;
    // SAFETY: slot 16 is GetCurrentPattern.
    let get_pattern: GetPatternFn =
        unsafe { std::mem::transmute(*(element as *const *const usize).offset(16)) };
    let mut pattern: *mut c_void = std::ptr::null_mut();
    // SAFETY: `pattern` is set by the call on success.
    let hr = unsafe { get_pattern(element, pattern_id, &raw mut pattern) };
    if hr as u32 >= 0x8000_0000 || pattern.is_null() {
        return None;
    }
    let text = if pattern_id == UIA_TextPatternId {
        // DocumentRange is slot 7 on IUIAutomationTextPattern.
        type DocRangeFn = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32;
        // SAFETY: slot 7 is DocumentRange.
        let doc_range: DocRangeFn =
            unsafe { std::mem::transmute(*(pattern as *const *const usize).offset(7)) };
        let mut range: *mut c_void = std::ptr::null_mut();
        // SAFETY: `range` is set by the call on success.
        let hr2 = unsafe { doc_range(pattern, &raw mut range) };
        if hr2 as u32 >= 0x8000_0000 || range.is_null() {
            None
        } else {
            // GetText(maxLength) is slot 12 on IUIAutomationTextRange.
            type GetTextFn = unsafe extern "system" fn(*mut c_void, i32, *mut *mut u16) -> i32;
            // SAFETY: slot 12 is GetText on IUIAutomationTextRange.
            let get_text: GetTextFn =
                unsafe { std::mem::transmute(*(range as *const *const usize).offset(12)) };
            let mut bstr: *mut u16 = std::ptr::null_mut();
            // SAFETY: `bstr` is set by the call on success.
            let hr3 = unsafe { get_text(range, MAX_APPSHOT_TEXT_CHARS as i32, &raw mut bstr) };
            let s = if (hr3 as u32) < 0x8000_0000 {
                let t = bstr_to_string(bstr);
                free_bstr(bstr);
                Some(t)
            } else {
                None
            };
            release(range);
            s
        }
    } else {
        // CurrentValue is slot 4 on IUIAutomationValuePattern.
        type CurrentValueFn = unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> i32;
        // SAFETY: slot 4 is CurrentValue.
        let current_value: CurrentValueFn =
            unsafe { std::mem::transmute(*(pattern as *const *const usize).offset(4)) };
        let mut bstr: *mut u16 = std::ptr::null_mut();
        // SAFETY: `bstr` is set by the call on success.
        let hr2 = unsafe { current_value(pattern, &raw mut bstr) };
        if (hr2 as u32) < 0x8000_0000 {
            let t = bstr_to_string(bstr);
            free_bstr(bstr);
            Some(t)
        } else {
            None
        }
    };
    release(pattern);
    text
}

pub(crate) fn release(ptr: *mut c_void) {
    if ptr.is_null() {
        return;
    }
    // IUnknown::Release is vtable slot 2.
    type ReleaseFn = unsafe extern "system" fn(*mut c_void) -> u32;
    // SAFETY: slot 2 is Release on every COM interface used here.
    let release_fn: ReleaseFn =
        unsafe { std::mem::transmute(*(ptr as *const *const usize).offset(2)) };
    // SAFETY: `ptr` is a live COM pointer.
    unsafe { release_fn(ptr) };
}
