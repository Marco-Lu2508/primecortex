//! Native Windows desktop automation argv builders (#12).
//!
//! Zero extra crate dependencies: drives built-in .NET (`System.Drawing`,
//! `System.Windows.Forms`) and Win32 `user32.dll` via `powershell.exe
//! -NoProfile -NonInteractive -Command` with strict escaping of inputs.

/// Escape arbitrary text for PowerShell single-quoted string literals.
#[must_use]
pub fn ps_single_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "''"))
}

/// Escape literal text for `System.Windows.Forms.SendKeys::SendWait`.
#[must_use]
pub fn escape_sendkeys(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '+' | '^' | '%' | '~' | '(' | ')' | '{' | '}' | '[' | ']' => {
                out.push('{');
                out.push(ch);
                out.push('}');
            }
            '\n' => out.push_str("{ENTER}"),
            '\r' => {}
            '\t' => out.push_str("{TAB}"),
            c => out.push(c),
        }
    }
    out
}

/// Build PowerShell argv capturing the primary screen to `output_path` as PNG.
#[must_use]
pub fn win_screenshot_argv(output_path: &str) -> Vec<String> {
    let out_q = ps_single_quote(output_path);
    let script = format!(
        "$ErrorActionPreference='Stop'; \
Add-Type -MemberDefinition '[DllImport(\"user32.dll\")] public static extern bool SetProcessDPIAware();' -Name DPI -Namespace PC; \
[PC.DPI]::SetProcessDPIAware()|Out-Null; \
Add-Type -AssemblyName System.Windows.Forms,System.Drawing; \
$b=[System.Windows.Forms.SystemInformation]::VirtualScreen; \
$bmp=New-Object System.Drawing.Bitmap($b.Width,$b.Height); \
$g=[System.Drawing.Graphics]::FromImage($bmp); \
$g.CopyFromScreen($b.Location,[System.Drawing.Point]::Empty,$b.Size); \
$bmp.Save({out_q},[System.Drawing.Imaging.ImageFormat]::Png); \
$g.Dispose(); $bmp.Dispose()"
    );
    vec![
        "powershell.exe".into(),
        "-NoProfile".into(),
        "-NonInteractive".into(),
        "-WindowStyle".into(),
        "Hidden".into(),
        "-Command".into(),
        script,
    ]
}

/// Build PowerShell argv moving cursor to `(x, y)` and clicking button (`1`=left, `2`=middle, `3`=right).
#[must_use]
pub fn win_click_argv(x: i32, y: i32, button: u8) -> Vec<String> {
    let (down, up) = match button {
        2 => (0x0020u32, 0x0040u32), // middle
        3 => (0x0008u32, 0x0010u32), // right
        _ => (0x0002u32, 0x0004u32), // left
    };
    let script = format!(
        "$ErrorActionPreference='Stop'; \
Add-Type -MemberDefinition '[DllImport(\"user32.dll\")] public static extern bool SetProcessDPIAware(); [DllImport(\"user32.dll\")] public static extern bool SetCursorPos(int X,int Y); [DllImport(\"user32.dll\")] public static extern void mouse_event(uint f,uint dx,uint dy,uint d,UIntPtr e);' -Name U32 -Namespace PC; \
[PC.U32]::SetProcessDPIAware()|Out-Null; \
if (-not [PC.U32]::SetCursorPos({x},{y})) {{ throw 'SetCursorPos failed' }}; \
Start-Sleep -Milliseconds 15; \
[PC.U32]::mouse_event({down},0,0,0,[UIntPtr]::Zero); \
Start-Sleep -Milliseconds 15; \
[PC.U32]::mouse_event({up},0,0,0,[UIntPtr]::Zero)"
    );
    vec![
        "powershell.exe".into(),
        "-NoProfile".into(),
        "-NonInteractive".into(),
        "-WindowStyle".into(),
        "Hidden".into(),
        "-Command".into(),
        script,
    ]
}

/// Build PowerShell argv typing literal `text` into the focused window.
#[must_use]
pub fn win_type_argv(text: &str) -> Vec<String> {
    let escaped = ps_single_quote(&escape_sendkeys(text));
    let script = format!(
        "$ErrorActionPreference='Stop'; \
Add-Type -AssemblyName System.Windows.Forms; \
[System.Windows.Forms.SendKeys]::SendWait({escaped})"
    );
    vec![
        "powershell.exe".into(),
        "-NoProfile".into(),
        "-NonInteractive".into(),
        "-WindowStyle".into(),
        "Hidden".into(),
        "-Command".into(),
        script,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_sendkeys_and_builds_safe_windows_argv() {
        assert_eq!(escape_sendkeys("a+b%(c)\n"), "a{+}b{%}{(}c{)}{ENTER}");
        assert_eq!(ps_single_quote("it's"), "'it''s'");
        let shot = win_screenshot_argv("C:\\tmp\\out.png");
        assert_eq!(shot[0], "powershell.exe");
        assert_eq!(shot[4], "Hidden");
        assert!(shot[6].contains("ImageFormat]::Png"));
        let clk = win_click_argv(120, 240, 3);
        assert!(clk[6].contains("SetCursorPos(120,240)"));
        assert!(clk[6].contains("mouse_event(8,0,0,0"));
        let typ = win_type_argv("hi+1");
        assert!(typ[6].contains("'hi{+}1'"));
    }
}
