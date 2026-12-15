//! Browser cookie-consent policy: never consent on the user's behalf.
//!
//! The harness classifies consent-banner buttons and reports them in
//! the observation so the model (through the normal, confirmation-
//! gated click path) decides. The only automatic click ever taken is
//! a single reject-labelled button, and only in `RejectOnly` mode.
//! Accept/agree/allow buttons are never clicked automatically in any
//! mode.
use super::*;

/// How aggressively the browser harness may act on a consent banner,
/// from `PRIMECORTEX_BROWSER_CONSENT` (`report` | `reject` | `off`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConsentPolicy {
    /// Detect and report the banner; click nothing (default).
    Report,
    /// Report, and additionally click exactly one reject-labelled
    /// button when one is present.
    RejectOnly,
    /// No detection at all.
    Off,
}

static CONSENT_ENV_WARNED: OnceLock<()> = OnceLock::new();

impl ConsentPolicy {
    /// Parse an env value; unknown values fall back to `Report`.
    pub(crate) fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("reject" | "rejectonly" | "reject-only") => Self::RejectOnly,
            Some("off") => Self::Off,
            _ => Self::Report,
        }
    }

    /// Whether `raw` is a recognised value (empty/missing counts known).
    pub(crate) fn is_known(raw: Option<&str>) -> bool {
        match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            None | Some("") | Some("report" | "reject" | "rejectonly" | "reject-only" | "off") => {
                true
            }
            Some(_) => false,
        }
    }

    /// Policy from `PRIMECORTEX_BROWSER_CONSENT`; an unknown value
    /// falls back to `Report` with a one-time stderr warning.
    pub(crate) fn from_env() -> Self {
        let raw = std::env::var("PRIMECORTEX_BROWSER_CONSENT").ok();
        if !Self::is_known(raw.as_deref())
            && CONSENT_ENV_WARNED.set(()).is_ok()
            && let Some(v) = raw.as_deref()
        {
            eprintln!(
                "primecortex: ignoring unknown PRIMECORTEX_BROWSER_CONSENT={v:?}; using report"
            );
        }
        Self::parse(raw.as_deref())
    }
}

/// Classification of one consent-banner button label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConsentButtonKind {
    /// Grants consent ("Accept all", "Alle akzeptieren", ...).
    Accept,
    /// Refuses / minimises consent ("Reject all", "Nur notwendige").
    Reject,
    /// Opens preference/settings UI ("Cookie settings", ...).
    Settings,
    /// Anything else visible inside a detected banner context.
    Unknown,
}

impl ConsentButtonKind {
    /// Stable wire name used in observation JSON.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Accept => "accept",
            Self::Reject => "reject",
            Self::Settings => "settings",
            Self::Unknown => "unknown",
        }
    }
}

/// One detected banner button (wire shape `{label, kind, ref}`).
/// `x`/`y` are viewport coordinates kept for the internal RejectOnly
/// click and are not serialized.
#[derive(Debug, Clone)]
pub(crate) struct ConsentButtonInfo {
    pub(crate) label: String,
    pub(crate) kind: ConsentButtonKind,
    pub(crate) ref_id: Option<String>,
    pub(crate) x: f64,
    pub(crate) y: f64,
}

/// What the observation carries as `consent_banner`.
#[derive(Debug, Clone)]
pub(crate) struct ConsentReport {
    pub(crate) buttons: Vec<ConsentButtonInfo>,
    /// `\"rejected\"` when RejectOnly clicked a reject button.
    pub(crate) action: Option<String>,
    /// Label of the button clicked by RejectOnly, if any.
    pub(crate) clicked_label: Option<String>,
}

impl ConsentReport {
    /// Serialize to the `consent_banner` observation field. `ref` is
    /// the snapshot element reference when one was attached, else the
    /// visible label (a valid click target for `browser.cua`).
    pub(crate) fn to_json(&self) -> serde_json::Value {
        let buttons: Vec<serde_json::Value> = self
            .buttons
            .iter()
            .map(|b| {
                serde_json::json!({
                    "label": b.label,
                    "kind": b.kind.as_str(),
                    "ref": b.ref_id.clone().unwrap_or_else(|| b.label.clone()),
                })
            })
            .collect();
        let mut out = serde_json::json!({ "detected": true, "buttons": buttons });
        if let Some(action) = &self.action {
            out["action"] = serde_json::json!(action);
        }
        out
    }
}

/// One raw detection hit (label + viewport centre) before classification.
#[derive(Debug, Clone)]
pub(crate) struct ConsentCandidate {
    pub(crate) label: String,
    pub(crate) x: f64,
    pub(crate) y: f64,
}

/// Build a report from raw candidates: classify, dedupe by normalized
/// label (first occurrence wins), cap at 12 buttons.
pub(crate) fn report_from_candidates(candidates: Vec<ConsentCandidate>) -> Option<ConsentReport> {
    let mut buttons: Vec<ConsentButtonInfo> = Vec::new();
    for c in candidates {
        let label = c.label.trim().to_owned();
        if label.is_empty() {
            continue;
        }
        let norm = normalize_consent_label(&label);
        if buttons
            .iter()
            .any(|b| normalize_consent_label(&b.label) == norm)
        {
            continue;
        }
        buttons.push(ConsentButtonInfo {
            kind: classify_consent_label(&label),
            label,
            ref_id: None,
            x: c.x,
            y: c.y,
        });
        if buttons.len() >= 12 {
            break;
        }
    }
    if buttons.is_empty() {
        None
    } else {
        Some(ConsentReport {
            buttons,
            action: None,
            clicked_label: None,
        })
    }
}

/// Index of the first reject-classified button (the only button
/// RejectOnly may ever click), if any.
pub(crate) fn select_reject_index(report: &ConsentReport) -> Option<usize> {
    report
        .buttons
        .iter()
        .position(|b| b.kind == ConsentButtonKind::Reject)
}

/// Attach snapshot refs (`@eN` for `browser.snapshot`, numeric AX ids
/// for `browser.cua`) to buttons by normalized label, first unused
/// match wins.
pub(crate) fn attach_refs_by_name(report: &mut ConsentReport, candidates: &[(String, String)]) {
    let mut used = std::collections::HashSet::new();
    for b in &mut report.buttons {
        let norm = normalize_consent_label(&b.label);
        for (name, ref_id) in candidates {
            if !used.contains(ref_id) && normalize_consent_label(name) == norm {
                b.ref_id = Some(ref_id.clone());
                used.insert(ref_id.clone());
                break;
            }
        }
    }
}

/// Normalize a label for consent matching: Unicode lowercase,
/// punctuation becomes a space (except `&`), whitespace collapsed.
pub(crate) fn normalize_consent_label(raw: &str) -> String {
    raw.to_lowercase()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '&' {
                c
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Classify a consent button label. Checked in reject → accept →
/// settings order with exact-or-prefix matching on the normalized
/// label, so phrases like "continue without accepting" or "accept
/// necessary only" classify as reject and never via an accept substring.
pub(crate) fn classify_consent_label(raw: &str) -> ConsentButtonKind {
    let norm = normalize_consent_label(raw);
    if norm.is_empty() {
        return ConsentButtonKind::Unknown;
    }
    if label_matches(&norm, REJECT_LABELS) {
        ConsentButtonKind::Reject
    } else if label_matches(&norm, ACCEPT_LABELS) {
        ConsentButtonKind::Accept
    } else if label_matches(&norm, SETTINGS_LABELS) {
        ConsentButtonKind::Settings
    } else {
        ConsentButtonKind::Unknown
    }
}

/// Exact-or-word-boundary-prefix match against normalized entries.
fn label_matches(norm: &str, entries: &[&str]) -> bool {
    entries.iter().any(|e| {
        norm == *e
            || norm
                .strip_prefix(e)
                .is_some_and(|rest| rest.starts_with(' ') || rest.starts_with('-'))
    })
}

/// Reject / necessary-only labels (multilingual). These are checked
/// first so reject phrases containing "accept" still classify reject.
const REJECT_LABELS: &[&str] = &[
    "continue without accepting",
    "without accepting",
    "accept necessary only",
    "accept only necessary",
    "reject all",
    "reject",
    "decline all",
    "decline",
    "deny all",
    "deny",
    "only necessary",
    "necessary only",
    "necessary cookies only",
    "only essential",
    "essential only",
    "essential cookies only",
    "use necessary only",
    "no thanks",
    "alle ablehnen",
    "ablehnen",
    "nur notwendige",
    "nur essenzielle",
    "nur erforderliche",
    "nur notwendige cookies",
    "nur essenzielle cookies",
    "refuser",
    "tout refuser",
    "refuser tous les cookies",
    "rechazar",
    "rechazar todo",
    "solo necesarias",
    "rifiuta",
    "rifiuta tutto",
    "solo necessari",
    "solo essenziali",
    "weigeren",
    "alles weigeren",
    "alle weigeren",
    "afwijzen",
    "alles afwijzen",
    "alle afwijzen",
    "alleen noodzakelijk",
    "alleen essentieel",
];

/// Accept/agree labels — classification only; never a click target.
const ACCEPT_LABELS: &[&str] = &[
    "accept all",
    "accept all cookies",
    "accept cookies",
    "accept",
    "agree",
    "i agree",
    "allow all",
    "allow all cookies",
    "allow",
    "zustimmen",
    "alle akzeptieren",
    "akzeptieren und weiter",
    "akzeptieren & weiter",
    "alles akzeptieren",
    "alle cookies akzeptieren",
    "akzeptieren",
    "einverstanden",
    "alle zulassen",
    "ok verstanden",
    "verstanden",
    "accepter tout",
    "accepter",
    "aceptar todo",
    "aceptar",
    "accetta tutto",
    "accetta",
    "accepteren",
    "alles accepteren",
    "alle accepteren",
];

/// Settings/preferences labels — classification only.
const SETTINGS_LABELS: &[&str] = &[
    "settings",
    "cookie settings",
    "manage preferences",
    "manage cookie preferences",
    "preferences",
    "customize",
    "customise",
    "configure",
    "configuration",
    "einstellungen",
    "cookie einstellungen",
    "datenschutzeinstellungen",
    "paramètres",
    "parametres",
    "ajustes",
    "configuración",
    "configuracion",
    "impostazioni",
    "configurazione",
    "instellingen",
    "cookievoorkeuren",
    "aanpassen",
];
