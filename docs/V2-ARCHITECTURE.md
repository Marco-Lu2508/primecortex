# PrimeCortex v1.1 → v2.0 Architecture & Operational Status

Pure-Rust, self-hosted, single-binary agent harness backed by **CortexDB**.
Zero personal data, zero hardcoded vendor lock-in, zero new root Cargo dependencies.

## Implemented & Tested in Core Workspace (`v1.1` → `v2.0`)

| Area | Module(s) | Live API / Surface |
|---|---|---|
| Proactive Open Loops & `L0..L3` autonomy | `primecortex-orchestrate::open_loops`, `proactive_events.rs`, `daemon_proactive.rs` | `GET/POST /api/loops`, `POST /api/loops/{id}/event`, `POST /api/loops/{id}/status`, `DELETE /api/loops/{id}`, `POST /api/proactive/event/{id}`, `GET /api/v2/daemon/proactive` |
| Team Policies & Local GPU Scheduling | `teams_policy.rs`, `teams.rs`, `task_queue.rs` | `CostBased` / `CapacityBased` / `Hybrid`, `read_only` tool stripping, `tool_allowlist`, `max_concurrent_slots` semaphore, `GET/POST /api/v2/tasks`, `/claim`, `/{id}/complete`, `/{id}/fail` |
| Adaptive Perception & Browser Hardening | `primecortex-provider::{perception, frame_ring}`, `browser_cdp.rs` | `GET /api/perception` (`RealtimeLive` / `VideoClip` / `FrameDiffAndAxDelta`), bounded frame-diff ring buffer, loopback-only CDP WebSocket URL guard |
| Data Residency & Air-Gapped Mode | `primecortex-provider::{residency, airgap}` | `DataClassification` × `ProviderLocality`, URL locality inference (`infer_provider_locality`), `AirGapPolicy`, constant-time SHA-256 manifest verifier |
| Idempotency Ledger & DLQ | `action_ledger.rs`, `web/dlq_api.rs` | `GET /api/dlq`, `POST /api/dlq/{key}/retry` |
| Contacts, Comms Policy, Calls & Meetings | `contacts.rs`, `comms_policy.rs`, `call_bridge.rs`, `meeting_notes.rs`, `enterprise_plugins_form.rs` | `GET/POST/DELETE /api/contacts`, `POST /api/comms/evaluate`, `POST /api/v2/meetings/extract`, Twilio form-encoded `send_sms` & `start_call`, recording-consent gate |
| Gateways & Self-Hosted Connectors | `nextcloud_talk_tts.rs`, `telegram/buttons.rs`, `enterprise_plugins.rs`, `mail_dav.rs`, `email_alias.rs` | Nextcloud Talk WebDAV+OCS TTS reply, Telegram inline buttons/edit/callbacks (`CallbackAction`), native `home-assistant` connector, CRLF-safe RFC-5322 & iCal/CalDAV builders, email sub-address parser |
| Security, Privacy, RBAC & Audit | `dlp_firewall.rs`, `audit_chain.rs`, `rbac.rs`, `forget_topic.rs`, `version_store.rs`, `web/totp.rs`, `sandbox_egress.rs` | `GET /api/audit/verify`, `POST /api/v2/dlp/scan`, `POST /api/v2/rbac/check`, `POST /api/v2/forget`, `GET/POST /api/v2/versions` + `/rollback`, RFC-6238 HMAC-SHA256 TOTP & revocable agent identities, sandbox egress validator |
| Finance, Vector RAG & Documents | `finance_math.rs`, `primecortex-memory::vector_acl`, `office_writer.rs` | `POST /api/v2/finance/reconcile` (exact `i128` cents/bps), pre-retrieval ACL cosine vector index, formula-safe CSV, escaped HTML reports, argv-safe `ffmpeg` clipping |
| Observability, Watchdog & Control Plane | `meta_supervisor.rs`, `health_watchdog.rs`, `web/metrics.rs`, `web/control_plane.rs`, `web/control_plane_ui.rs` | `GET /metrics`, `GET /api/control-plane`, `GET /api/health/watchdog`, `GET /api/supervisor/bottlenecks`, `GET /control-plane` web console |
| A2A Persistence & Skill Extraction | `primecortex-a2a::persist`, `primecortex-skills::lifecycle` | Atomic `0600` task persistence across restarts, tool-sequence + outcome skill candidate extraction |
| Desktop Companion Scaffold | `desktop/src-tauri/`, `desktop/ui/index.html` | Separate Tauri 2 crate (system tray + daemon `/api/control-plane` bridge) outside root workspace |

## External Requirements / Remaining Operator Integrations

These items depend on external credentials, platform toolchains, or third-party infrastructure and are intentionally not mocked:

- Native **Tauri 2** desktop binaries require platform WebView/bundling toolchains (`webkit2gtk`/`appindicator` on Linux, Xcode on macOS, WebView2 on Windows) outside the core single-binary CI image.
- Real-time **SIP / Twilio Voice / Telnyx / LiveKit** media trunks and **Zoom / Teams / Google Meet** bots require live operator accounts and media endpoints.
- **macOS** (CoreGraphics/Accessibility) and **Windows** (UIAutomation/SendInput) native desktop automation backends require platform SDKs/runners.
- Full **OCR** on scanned PDFs/images requires an operator-configured OCR binary/model; **WebAuthn** hardware passkeys require browser/RP-ID ceremony wiring.
- External cross-harness CLI benchmarks (`claude` / `codex` / `pi` / `grok`) require those CLIs installed on the benchmark host.
