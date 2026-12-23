//! Native desktop control for real-time computer use: screen capture,
//! mouse and keyboard input, and a guard that hands control back the
//! moment the user touches mouse or keyboard.
//!
//! Points are normalized to `0..=1000` on the captured screen, the
//! convention vision models use, so the frame size sent to the model
//! never matters. Only Windows has a backend; elsewhere every call
//! returns [`ControlError::Unsupported`].

mod app;
mod appshot;
mod geometry;
mod keys;
mod sensitive;
#[cfg(windows)]
mod win;
#[cfg(windows)]
mod win_app;
#[cfg(windows)]
mod win_pointer;
#[cfg(windows)]
mod win_uia;

pub use app::{
    AppId, Refusal, control_text_at, focused_app, focused_control_text, is_forbidden_exe,
    on_secure_desktop, own_exe, refuse, window_at,
};
pub use appshot::{Appshot, capture_front_window};
pub use geometry::{Point, ScreenRect};
pub use keys::{KeyCombo, parse_combo};
pub use sensitive::{Sensitive, classify, classify_declared, classify_text};

use serde::Deserialize;

/// Longest text one action may type.
pub const MAX_TYPE_CHARS: usize = 10_000;
/// Longest time one step may hold keys or wait.
pub const MAX_HOLD_MS: u32 = 5_000;
/// How long the user must be idle before the agent may act again.
pub const TAKEOVER_IDLE_MS: u64 = 1_200;
/// Two Esc presses within this time stop the agent.
pub const DOUBLE_ESC_MS: u64 = 1_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlError {
    Unsupported,
    /// Esc was pressed twice, or the stop button was used.
    Stopped,
    /// The user is using mouse or keyboard right now.
    UserActive,
    Invalid(String),
    System(String),
}

impl std::fmt::Display for ControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported => f.write_str("desktop control is only available on Windows"),
            Self::Stopped => f.write_str("stopped by the user"),
            Self::UserActive => f.write_str("the user has taken over mouse or keyboard"),
            Self::Invalid(m) | Self::System(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for ControlError {}

pub type Result<T> = std::result::Result<T, ControlError>;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Button {
    #[default]
    Left,
    Right,
    Middle,
}

const fn one() -> u8 {
    1
}

/// One input action. Points are normalized (`0..=1000`).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Move {
        x: f64,
        y: f64,
    },
    Click {
        x: f64,
        y: f64,
        #[serde(default)]
        button: Button,
        /// 2 = double click, 3 = triple click.
        #[serde(default = "one")]
        count: u8,
    },
    Drag {
        x: f64,
        y: f64,
        to_x: f64,
        to_y: f64,
    },
    /// Wheel notches; positive `dy` scrolls down, positive `dx` right.
    Scroll {
        x: f64,
        y: f64,
        #[serde(default)]
        dx: i32,
        #[serde(default)]
        dy: i32,
    },
    Type {
        text: String,
    },
    /// For example `ctrl+shift+t` or `enter`; `right+up` holds both.
    Keys {
        keys: String,
        /// How long the keys stay down, for games.
        #[serde(default)]
        hold_ms: u32,
    },
    /// Let the program react before the next step.
    Wait {
        ms: u32,
    },
}

impl Action {
    /// Reject bad input before anything is sent to the system.
    pub fn validate(&self) -> Result<()> {
        let point = |x: f64, y: f64| Point { x, y }.validate();
        let limit = |name: &str, ms: u32| {
            if ms <= MAX_HOLD_MS {
                Ok(())
            } else {
                Err(ControlError::Invalid(format!(
                    "{name} must be at most {MAX_HOLD_MS}"
                )))
            }
        };
        match self {
            Self::Move { x, y } => point(*x, *y),
            Self::Click { x, y, count, .. } => {
                point(*x, *y)?;
                if (1..=3).contains(count) {
                    Ok(())
                } else {
                    Err(ControlError::Invalid("count must be 1, 2 or 3".into()))
                }
            }
            Self::Drag { x, y, to_x, to_y } => {
                point(*x, *y)?;
                point(*to_x, *to_y)
            }
            Self::Scroll { x, y, dx, dy } => {
                point(*x, *y)?;
                if dx.unsigned_abs() > 50 || dy.unsigned_abs() > 50 || (*dx == 0 && *dy == 0) {
                    return Err(ControlError::Invalid(
                        "scroll needs dx or dy between -50 and 50".into(),
                    ));
                }
                Ok(())
            }
            Self::Type { text } => {
                if text.is_empty() || text.chars().count() > MAX_TYPE_CHARS {
                    return Err(ControlError::Invalid(format!(
                        "text must have 1 to {MAX_TYPE_CHARS} characters"
                    )));
                }
                Ok(())
            }
            Self::Keys { keys, hold_ms } => {
                parse_combo(keys)?;
                limit("hold_ms", *hold_ms)
            }
            Self::Wait { ms } => limit("ms", *ms),
        }
    }
}

/// A captured screen as JPEG.
#[derive(Debug, Clone)]
pub struct Frame {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// Where the captured screen lies; needed to act on this frame.
    pub screen: ScreenRect,
}

/// Encode tightly packed RGB pixels.
#[cfg_attr(not(windows), allow(dead_code))]
fn encode_jpeg(rgb: &[u8], width: u32, height: u32, quality: u8) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(rgb.len() / 8);
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality.clamp(30, 95))
        .encode(rgb, width, height, image::ExtendedColorType::Rgb8)
        .map_err(|e| ControlError::System(format!("jpeg: {e}")))?;
    Ok(out)
}

/// Capture the screen with the active window, scaled so its longer
/// side is at most `max_side`.
pub fn capture(max_side: u32, quality: u8) -> Result<Frame> {
    #[cfg(windows)]
    return win::capture(max_side, quality);
    #[cfg(not(windows))]
    {
        let _ = (max_side, quality);
        Err(ControlError::Unsupported)
    }
}

/// First argument with which this program starts itself to bring the
/// system pointer back after a crash; the second is the process to wait
/// for. The host program passes it on to [`watch_pointer`].
pub const POINTER_WATCH: &str = "pointer-watch";

/// Wait until process `pid` has ended, then show the system pointer.
pub fn watch_pointer(pid: u32) {
    #[cfg(windows)]
    win_pointer::watch(pid);
    #[cfg(not(windows))]
    let _ = pid;
}

/// Show the system pointer, in case an earlier run could not.
pub fn restore_pointer() {
    #[cfg(windows)]
    win_pointer::restore();
}

/// Watches the user's own input while a session runs. Dropping it
/// removes the hooks.
pub struct Guard {
    #[cfg(windows)]
    inner: win::HookThread,
}

impl Guard {
    pub fn start() -> Result<Self> {
        #[cfg(windows)]
        return Ok(Self {
            inner: win::HookThread::start()?,
        });
        #[cfg(not(windows))]
        Err(ControlError::Unsupported)
    }

    /// Whether the agent may act now.
    pub fn check(&self) -> Result<()> {
        #[cfg(windows)]
        return self.inner.check();
        #[cfg(not(windows))]
        Err(ControlError::Unsupported)
    }

    /// Stop now, like pressing Esc twice.
    pub fn stop(&self) {
        #[cfg(windows)]
        self.inner.stop();
    }

    /// Allow actions again after a stop.
    pub fn resume(&self) {
        #[cfg(windows)]
        self.inner.resume();
    }

    /// Run one action on `screen`. `glide_ms` is the pointer travel
    /// time. The guard is checked between all steps, and pressed keys
    /// and buttons are released even when the action is interrupted.
    pub fn perform(&self, action: &Action, screen: ScreenRect, glide_ms: u32) -> Result<()> {
        action.validate()?;
        #[cfg(windows)]
        return win::perform(&self.inner, action, screen, glide_ms.min(2_000));
        #[cfg(not(windows))]
        {
            let _ = (screen, glide_ms);
            Err(ControlError::Unsupported)
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    fn parse(json: &str) -> Option<Action> {
        serde_json::from_str(json).ok()
    }

    #[test]
    fn keys_can_be_held_but_not_forever() {
        let ok = |json: &str| parse(json).is_some_and(|a| a.validate().is_ok());
        assert!(ok(r#"{"action":"keys","keys":"right+up","hold_ms":600}"#));
        assert!(ok(r#"{"action":"keys","keys":"enter"}"#));
        assert!(ok(r#"{"action":"wait","ms":300}"#));
        assert!(!ok(r#"{"action":"keys","keys":"right","hold_ms":5001}"#));
        assert!(!ok(r#"{"action":"wait","ms":60000}"#));
        assert!(!ok(r#"{"action":"wait"}"#));
    }

    #[test]
    fn actions_parse_with_defaults_and_refuse_unknown_fields() {
        assert_eq!(
            parse(r#"{"action":"click","x":10,"y":20}"#),
            Some(Action::Click {
                x: 10.0,
                y: 20.0,
                button: Button::Left,
                count: 1
            })
        );
        assert!(parse(r#"{"action":"click","x":10,"y":20,"cmd":"x"}"#).is_none());
        assert!(parse(r#"{"action":"run","keys":"a"}"#).is_none());
    }

    #[test]
    fn invalid_actions_are_refused_before_any_input() {
        for json in [
            r#"{"action":"click","x":1001,"y":0}"#,
            r#"{"action":"click","x":1,"y":-1}"#,
            r#"{"action":"click","x":1,"y":1,"count":4}"#,
            r#"{"action":"scroll","x":1,"y":1}"#,
            r#"{"action":"scroll","x":1,"y":1,"dy":99}"#,
            r#"{"action":"type","text":""}"#,
            r#"{"action":"keys","keys":"ctrl+nope"}"#,
        ] {
            assert!(parse(json).unwrap().validate().is_err(), "{json}");
        }
    }

    #[test]
    fn frames_are_encoded_as_jpeg() {
        let jpeg = encode_jpeg(&[128; 16 * 8 * 3], 16, 8, 70).unwrap();
        assert_eq!(jpeg[..2], [0xFF, 0xD8]);
    }
}
