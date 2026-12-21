//! Pure-Rust email (RFC 5322) & CalDAV/CardDAV payload builders (#8).
//!
//! Guards against CRLF header injection and validates calendar/address fields
//! before any SMTP/CalDAV/CardDAV transport sends them.

use primecortex_types::{PrimeCortexError, Result};

fn reject_crlf(field: &str, value: &str) -> Result<()> {
    if value.contains('\r') || value.contains('\n') {
        return Err(PrimeCortexError::Tool(format!(
            "CRLF injection rejected in header `{field}`"
        )));
    }
    Ok(())
}

/// Build an RFC 5322 plain-text email payload with optional `In-Reply-To`.
pub fn build_rfc5322_message(
    from: &str,
    to: &str,
    subject: &str,
    in_reply_to: Option<&str>,
    body: &str,
) -> Result<String> {
    reject_crlf("From", from)?;
    reject_crlf("To", to)?;
    reject_crlf("Subject", subject)?;
    if let Some(irt) = in_reply_to {
        reject_crlf("In-Reply-To", irt)?;
    }
    let mut msg = format!(
        "From: {from}\r\nTo: {to}\r\nSubject: {subject}\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n"
    );
    if let Some(irt) = in_reply_to
        && !irt.trim().is_empty()
    {
        msg.push_str(&format!("In-Reply-To: {irt}\r\n"));
    }
    msg.push_str("\r\n");
    msg.push_str(&body.replace("\r\n", "\n").replace('\n', "\r\n"));
    Ok(msg)
}

fn escape_ical(raw: &str) -> String {
    raw.replace('\\', "\\\\")
        .replace(';', "\\;")
        .replace(',', "\\,")
        .replace('\r', "")
        .replace('\n', "\\n")
}

/// Build a standards-compliant iCalendar `VEVENT` document for CalDAV PUT.
#[must_use]
pub fn build_ical_vevent(
    uid: &str,
    summary: &str,
    dtstart_utc: &str,
    dtend_utc: &str,
    description: &str,
) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//PrimeCortex//EN\r\nBEGIN:VEVENT\r\nUID:{}\r\nSUMMARY:{}\r\nDTSTART:{}\r\nDTEND:{}\r\nDESCRIPTION:{}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        escape_ical(uid),
        escape_ical(summary),
        escape_ical(dtstart_utc),
        escape_ical(dtend_utc),
        escape_ical(description),
    )
}

fn escape_xml_attr(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\'', "&apos;")
}

/// Build a minimal CalDAV `calendar-query` REPORT XML body.
#[must_use]
pub fn build_caldav_report_xml(start_utc: &str, end_utc: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8" ?>
<C:calendar-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:prop><D:getetag/><C:calendar-data/></D:prop>
  <C:filter><C:comp-filter name="VCALENDAR"><C:comp-filter name="VEVENT">
    <C:time-range start="{}" end="{}"/>
  </C:comp-filter></C:comp-filter></C:filter>
</C:calendar-query>"#,
        escape_xml_attr(start_utc),
        escape_xml_attr(end_utc)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_rfc5322_and_blocks_crlf_injection() {
        assert!(build_rfc5322_message("a@b", "c@d\r\nBcc: evil@x", "hi", None, "body").is_err());
        let msg = build_rfc5322_message("a@b", "c@d", "Hello", Some("<m1@b>"), "Line 1\nLine 2")
            .expect("ok");
        assert!(msg.contains("In-Reply-To: <m1@b>\r\n"));
        assert!(msg.ends_with("Line 1\r\nLine 2"));

        let ics = build_ical_vevent(
            "u1",
            "Sync, Team; Q4",
            "20261222T100000Z",
            "20261222T103000Z",
            "Notes\nhere",
        );
        assert!(ics.contains("SUMMARY:Sync\\, Team\\; Q4\r\n"));
        assert!(ics.contains("DESCRIPTION:Notes\\nhere\r\n"));
    }
}
