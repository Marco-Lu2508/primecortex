//! Human-paced mouse/keyboard input helpers.
use super::*;

/// Deterministic lightweight pseudo-random jitter in `[-1.0, 1.0]` derived from step + timestamp
/// so mouse arcs & typing rhythms vary naturally without external RNG crates.
fn human_jitter(seed: u64) -> f64 {
    let mut x = seed
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    x ^= x >> 33;
    let unit = ((x >> 11) as f64) / ((1_u64 << 53) as f64);
    unit * 2.0 - 1.0
}

/// Move the virtual agent mouse smoothly along a natural cubic Bezier arc with Fitts's-Law
/// ease-in-out timing, dispatching real CDP `mouseMoved` events and live cursor broadcasts
/// so the user watches a fluid human-like hand glide across the screen.
pub(crate) async fn human_move_mouse(sess: &mut BrowserSession, to_x: f64, to_y: f64, label: &str) {
    let from_x = sess.cursor_x.clamp(0.0, f64::from(sess.width));
    let from_y = sess.cursor_y.clamp(0.0, f64::from(sess.height));
    let dx = to_x - from_x;
    let dy = to_y - from_y;
    let dist = dx.hypot(dy);
    if dist < 2.0 {
        sess.cursor_x = to_x;
        sess.cursor_y = to_y;
        sess.emit_cursor(to_x, to_y, "move", label);
        return;
    }

    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_nanos()).unwrap_or(17))
        .unwrap_or(17);

    // Perpendicular slight curve offset (realistic wrist arc, never a robotic straight line).
    let nx = -dy / dist;
    let ny = dx / dist;
    let arc = (dist * 0.14).clamp(12.0, 72.0) * if (seed & 1) == 0 { 1.0 } else { -1.0 };
    let c1x = from_x + dx * 0.30 + nx * arc * (0.7 + 0.3 * human_jitter(seed ^ 11));
    let c1y = from_y + dy * 0.30 + ny * arc * (0.7 + 0.3 * human_jitter(seed ^ 23));
    let c2x = from_x + dx * 0.75 + nx * arc * 0.45 * human_jitter(seed ^ 37);
    let c2y = from_y + dy * 0.75 + ny * arc * 0.45 * human_jitter(seed ^ 53);

    // Fitts's Law: ~6 steps for short moves (~65ms), up to 12 steps for long moves (~130ms).
    let steps = ((dist / 55.0).round() as usize).clamp(6, 12);
    for i in 1..=steps {
        let raw_t = (i as f64) / (steps as f64);
        // Smoothstep S-curve: accelerates gently, slows down naturally as it approaches the target.
        let t = raw_t * raw_t * (3.0 - 2.0 * raw_t);
        let mt = 1.0 - t;
        let x = mt * mt * mt * from_x
            + 3.0 * mt * mt * t * c1x
            + 3.0 * mt * t * t * c2x
            + t * t * t * to_x;
        let y = mt * mt * mt * from_y
            + 3.0 * mt * mt * t * c1y
            + 3.0 * mt * t * t * c2y
            + t * t * t * to_y;
        // Subtle 1px micro-hand tremor mid-flight, zero on final landing pixel.
        let tremor = if i < steps { 1.0 } else { 0.0 };
        let px =
            (x + tremor * human_jitter(seed ^ (i as u64 * 97))).clamp(0.0, f64::from(sess.width));
        let py =
            (y + tremor * human_jitter(seed ^ (i as u64 * 131))).clamp(0.0, f64::from(sess.height));

        sess.cursor_x = px;
        sess.cursor_y = py;
        sess.emit_cursor(px, py, "move", label);
        let _ = sess
            .cdp(
                "Input.dispatchMouseEvent",
                serde_json::json!({"type":"mouseMoved","x":px,"y":py,"button":"none","clickCount":0}),
            )
            .await;
        let delay_ms = 8 + (((human_jitter(seed ^ (i as u64 * 17)) + 1.0) * 3.0) as u64);
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
    }
}

/// Human-like click with configurable mouse button, click count, hold duration, and modifier mask.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn human_click_opts(
    sess: &mut BrowserSession,
    x: f64,
    y: f64,
    label: &str,
    button: &str,
    click_count: u32,
    duration_ms: u64,
    modifiers: i64,
) -> Result<()> {
    human_move_mouse(sess, x, y, label).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    sess.emit_cursor(x, y, "click", label);
    for c in 1..=click_count.max(1) {
        sess.cdp(
            "Input.dispatchMouseEvent",
            serde_json::json!({
                "type": "mousePressed",
                "x": x,
                "y": y,
                "button": button,
                "clickCount": c,
                "modifiers": modifiers
            }),
        )
        .await?;
        tokio::time::sleep(Duration::from_millis(duration_ms.clamp(20, 2000))).await;
        sess.cdp(
            "Input.dispatchMouseEvent",
            serde_json::json!({
                "type": "mouseReleased",
                "x": x,
                "y": y,
                "button": button,
                "clickCount": c,
                "modifiers": modifiers
            }),
        )
        .await?;
        if c < click_count {
            tokio::time::sleep(Duration::from_millis(35)).await;
        }
    }
    Ok(())
}

/// Human-like click: curved mouse glide → brief focus hover → ripple + press → realistic hold → release.
pub(crate) async fn human_click(
    sess: &mut BrowserSession,
    x: f64,
    y: f64,
    label: &str,
) -> Result<()> {
    human_click_opts(sess, x, y, label, "left", 1, 40, 0).await
}

/// Human-like drag & drop along a smooth cubic Bezier trajectory with held left mouse button.
pub(crate) async fn human_drag(
    sess: &mut BrowserSession,
    from_x: f64,
    from_y: f64,
    to_x: f64,
    to_y: f64,
) -> Result<()> {
    human_move_mouse(sess, from_x, from_y, "greift…").await;
    tokio::time::sleep(Duration::from_millis(25)).await;
    sess.emit_cursor(from_x, from_y, "drag", "zieht…");
    sess.cdp(
        "Input.dispatchMouseEvent",
        serde_json::json!({"type":"mousePressed","x":from_x,"y":from_y,"button":"left","clickCount":1}),
    )
    .await?;
    let steps = 10usize;
    for i in 1..=steps {
        let raw_t = (i as f64) / (steps as f64);
        let t = raw_t * raw_t * (3.0 - 2.0 * raw_t);
        let px = from_x + (to_x - from_x) * t;
        let py = from_y + (to_y - from_y) * t;
        sess.cursor_x = px;
        sess.cursor_y = py;
        sess.emit_cursor(px, py, "move", "zieht…");
        let _ = sess
            .cdp(
                "Input.dispatchMouseEvent",
                serde_json::json!({"type":"mouseMoved","x":px,"y":py,"button":"left","buttons":1,"clickCount":0}),
            )
            .await;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    sess.cdp(
        "Input.dispatchMouseEvent",
        serde_json::json!({"type":"mouseReleased","x":to_x,"y":to_y,"button":"left","clickCount":1}),
    )
    .await?;
    Ok(())
}

/// Human-like character-by-character typing with realistic inter-key cadence.
pub(crate) async fn human_type(sess: &mut BrowserSession, text: &str, label: &str) -> Result<()> {
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_nanos()).unwrap_or(29))
        .unwrap_or(29);
    let total = text.chars().count();
    let short_lbl = format!("tippt ({label})");
    sess.emit_cursor(sess.cursor_x, sess.cursor_y, "type", &short_lbl);

    // Snappy human typing cadence (~1s max for long strings).
    // Prefer real keyDown+keyUp events for printable ASCII so controlled inputs,
    // formula editors (MathQuill/Mathegym) and keydown-driven widgets advance the
    // caret properly instead of reversing characters under `Input.insertText`.
    let base_ms: u64 = if total > 40 { 8 } else { 14 };
    for (idx, ch) in text.chars().enumerate() {
        if ch.is_ascii() && !ch.is_ascii_control() {
            let s = ch.to_string();
            let upper = ch.to_ascii_uppercase();
            let code = if ch.is_ascii_alphabetic() {
                format!("Key{upper}")
            } else if ch.is_ascii_digit() {
                format!("Digit{ch}")
            } else if ch == ' ' {
                "Space".to_owned()
            } else {
                String::new()
            };
            let vk = if ch.is_ascii_alphanumeric() || ch == ' ' {
                i64::from(upper as u32)
            } else {
                0
            };
            let modifiers = if ch.is_ascii_uppercase() { 8 } else { 0 };
            let _ = sess
                .cdp(
                    "Input.dispatchKeyEvent",
                    serde_json::json!({
                        "type": "keyDown",
                        "key": s,
                        "code": code,
                        "text": s,
                        "unmodifiedText": s,
                        "windowsVirtualKeyCode": vk,
                        "nativeVirtualKeyCode": vk,
                        "modifiers": modifiers,
                    }),
                )
                .await;
            let _ = sess
                .cdp(
                    "Input.dispatchKeyEvent",
                    serde_json::json!({
                        "type": "keyUp",
                        "key": s,
                        "code": code,
                        "windowsVirtualKeyCode": vk,
                        "nativeVirtualKeyCode": vk,
                        "modifiers": modifiers,
                    }),
                )
                .await;
        } else if ch == '\n' {
            let _ = sess
                .cdp(
                    "Input.dispatchKeyEvent",
                    serde_json::json!({
                        "type": "keyDown",
                        "key": "Enter",
                        "code": "Enter",
                        "text": "\r",
                        "windowsVirtualKeyCode": 13,
                    }),
                )
                .await;
            let _ = sess
                .cdp(
                    "Input.dispatchKeyEvent",
                    serde_json::json!({
                        "type": "keyUp",
                        "key": "Enter",
                        "code": "Enter",
                        "windowsVirtualKeyCode": 13,
                    }),
                )
                .await;
        } else {
            let s = ch.to_string();
            sess.cdp("Input.insertText", serde_json::json!({ "text": s }))
                .await?;
        }
        let jitter = ((human_jitter(seed ^ (idx as u64 * 41)) + 1.0) * 16.0) as u64;
        let pause = if ch == ' ' { jitter + 14 } else { jitter };
        tokio::time::sleep(Duration::from_millis(base_ms + pause)).await;
    }
    Ok(())
}

/// Smooth multi-step mouseWheel scrolling at an arbitrary viewport coordinate in any direction.
pub(crate) async fn human_scroll_at(
    sess: &mut BrowserSession,
    cx: f64,
    cy: f64,
    total_dx: f64,
    total_dy: f64,
) {
    human_move_mouse(sess, cx, cy, "scrollt…").await;
    let steps = 10usize;
    let step_dx = total_dx / (steps as f64);
    let step_dy = total_dy / (steps as f64);
    for _ in 0..steps {
        sess.emit_cursor(cx, cy, "scroll", "scrollt…");
        let _ = sess
            .cdp(
                "Input.dispatchMouseEvent",
                serde_json::json!({
                    "type": "mouseWheel",
                    "x": cx,
                    "y": cy,
                    "deltaX": step_dx,
                    "deltaY": step_dy,
                }),
            )
            .await;
        tokio::time::sleep(Duration::from_millis(24)).await;
    }
}
