//! Which program owns a window, and which programs may never be
//! controlled (terminals, this app, elevated windows, security
//! prompts). Pure classification plus the two Win32 queries the
//! gate needs; the classification is unit-tested on every platform.

/// The program behind one window, found before a step runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppId {
    /// Stored and compared identifier: the executable file name for a
    /// classic program, or the app user model id for a packaged app.
    pub id: String,
    /// Full executable path when there is one (never a window title).
    pub exe_path: Option<String>,
    /// Short name for the permission question, e.g. `mspaint.exe`.
    pub display: String,
    /// The process runs with administrative rights.
    pub elevated: bool,
    /// The window has the keyboard focus.
    pub focused: bool,
}

/// Executable names that are never controlled, whatever the mode.
const FORBIDDEN_EXE: &[&str] = &[
    "windowsterminal.exe",
    "wt.exe",
    "conhost.exe",
    "openconsole.exe",
    "powershell.exe",
    "powershell_ise.exe",
    "pwsh.exe",
    "cmd.exe",
    "wsl.exe",
    "wslhost.exe",
    "ubuntu.exe",
    "debian.exe",
    "kali.exe",
    "alacritty.exe",
    "wezterm-gui.exe",
    "wezterm.exe",
    "kitty.exe",
    "mintty.exe",
    "putty.exe",
    "securecrt.exe",
    "finalshell.exe",
    "tabby.exe",
    "hyper.exe",
    "cmder.exe",
    "console.exe",
    "windownspowershell.exe",
    "windowspowershell.exe",
];

/// Base name of a Windows path, lower-cased.
fn base_name(path: &str) -> String {
    let trimmed = path.trim().trim_end_matches(['\\', '/']);
    let base = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed);
    base.to_lowercase()
}

/// Whether `exe` (a file name or a full path) is one of the programs
/// that must never be controlled.
#[must_use]
pub fn is_forbidden_exe(exe: &str) -> bool {
    FORBIDDEN_EXE.contains(&base_name(exe).as_str())
}

/// The own-process names, compared against our own executable.
pub(crate) fn is_own(exe: &str, own_exe: &str) -> bool {
    !own_exe.is_empty() && base_name(exe) == base_name(own_exe)
}

/// Why a program may not be controlled now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// A terminal, a host process, or PrimeCortex itself.
    Forbidden,
    /// An elevated window.
    Elevated,
    /// A Windows security or credential prompt.
    SecurityPrompt,
}

impl Refusal {
    /// Sentence for the model and the logs (never typed text).
    #[must_use]
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Forbidden => {
                "terminals, this app's own windows and system consoles are never controlled"
            }
            Self::Elevated => "an elevated (administrator) window is never controlled",
            Self::SecurityPrompt => "a Windows security or credential prompt is never controlled",
        }
    }
}

/// Definitive checks that hold in every mode, including full access.
/// `None` means the program may be controlled (subject to permission).
#[must_use]
pub fn refuse(app: &AppId, own_exe: &str) -> Option<Refusal> {
    let exe = app.exe_path.as_deref().unwrap_or(&app.id);
    if is_forbidden_exe(exe) || is_forbidden_exe(&app.id) {
        return Some(Refusal::Forbidden);
    }
    if is_own(exe, own_exe) || is_own(&app.id, own_exe) {
        return Some(Refusal::Forbidden);
    }
    if app
        .exe_path
        .as_deref()
        .is_some_and(|p| base_name(p) == "consent.exe")
    {
        return Some(Refusal::SecurityPrompt);
    }
    if app.id.to_lowercase().starts_with("consent")
        || app.display.to_lowercase().contains("credential")
    {
        return Some(Refusal::SecurityPrompt);
    }
    app.elevated.then_some(Refusal::Elevated)
}

/// The program under the physical pixel, or the focused one.
/// `None` when neither can be identified (the gate then refuses).
#[must_use]
pub fn window_at(pixel: (i32, i32)) -> Option<AppId> {
    #[cfg(windows)]
    return crate::win_app::app_at(pixel);
    #[cfg(not(windows))]
    {
        let _ = pixel;
        None
    }
}

/// Whether the input desktop is not the user's normal one (a UAC
/// prompt or a locked screen runs on a secure desktop).
#[must_use]
pub fn on_secure_desktop() -> bool {
    #[cfg(windows)]
    return crate::win_app::on_secure_desktop();
    #[cfg(not(windows))]
    false
}

/// The focused program.
#[must_use]
pub fn focused_app() -> Option<AppId> {
    #[cfg(windows)]
    return crate::win_app::focused_app();
    #[cfg(not(windows))]
    None
}

/// Our own executable path, for the never-ourselves rule.
#[must_use]
pub fn own_exe() -> String {
    #[cfg(windows)]
    return crate::win_app::own_exe();
    #[cfg(not(windows))]
    {
        std::env::current_exe()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

/// The text of the control under the pixel (UI Automation).
/// `None` when automation is unavailable; the caller then falls
/// back to the model's own declaration only.
#[must_use]
pub fn control_text_at(pixel: (i32, i32)) -> Option<String> {
    #[cfg(windows)]
    return crate::win_uia::control_text_at(pixel);
    #[cfg(not(windows))]
    {
        let _ = pixel;
        None
    }
}

/// The focused control's text (UI Automation).
#[must_use]
pub fn focused_control_text() -> Option<String> {
    #[cfg(windows)]
    return crate::win_uia::focused_control_text();
    #[cfg(not(windows))]
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(id: &str, exe: Option<&str>) -> AppId {
        AppId {
            id: id.to_owned(),
            exe_path: exe.map(ToOwned::to_owned),
            display: id.to_owned(),
            elevated: false,
            focused: false,
        }
    }

    #[test]
    fn terminals_hosts_and_own_program_are_never_controlled() {
        let own = r"C:\Apps\PrimeCortex.exe";
        for exe in [
            "WindowsTerminal.exe",
            r"C:\Windows\System32\conhost.exe",
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
            "pwsh.exe",
            "cmd.exe",
            "wsl.exe",
            "OpenConsole.exe",
            "Alacritty.exe",
        ] {
            let a = app("x.exe", Some(exe));
            assert_eq!(refuse(&a, own), Some(Refusal::Forbidden), "{exe}");
        }
        let mine = app("PrimeCortex.exe", Some(own));
        assert_eq!(refuse(&mine, own), Some(Refusal::Forbidden));
        let other = app("notepad.exe", Some(r"C:\Windows\notepad.exe"));
        assert_eq!(refuse(&other, own), None);
    }

    #[test]
    fn elevated_and_security_prompts_are_refused() {
        let own = r"C:\Apps\PrimeCortex.exe";
        let mut admin = app("regedit.exe", Some(r"C:\Windows\regedit.exe"));
        admin.elevated = true;
        assert_eq!(refuse(&admin, own), Some(Refusal::Elevated));
        let consent = app("consent.exe", Some(r"C:\Windows\System32\consent.exe"));
        assert_eq!(refuse(&consent, own), Some(Refusal::SecurityPrompt));
        let prompt = app("useraccountcontrolsettings", None);
        assert_eq!(refuse(&prompt, own), None, "unknown id must not match");
    }

    #[test]
    fn names_are_matched_by_executable_not_title() {
        assert!(is_forbidden_exe(r"C:\x\WT.EXE"));
        assert!(!is_forbidden_exe("terminal notes.txt"));
        assert!(!is_forbidden_exe("notpowershell.exe"));
    }
}
