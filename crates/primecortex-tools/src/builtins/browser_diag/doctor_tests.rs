use super::probe::{chromium_doctor_report_for, probe_chromium_binary};
use super::tests::{SANDBOX_SCRIPT, fake_dir, write_executable};
use primecortex_types::PrimeCortexError;
use std::time::{Duration, Instant};

/// Doctor probe against fake (a): classified sandbox hint, fast,
/// no `--no-sandbox` auto-added by the probe.
#[cfg(unix)]
#[tokio::test]
async fn doctor_probe_reports_sandbox_hint_fast() {
    let dir = fake_dir("doctor-sandbox");
    let script = write_executable(&dir, "fake-chromium", SANDBOX_SCRIPT);
    let start = Instant::now();
    let err = probe_chromium_binary(&script, Duration::from_secs(10))
        .await
        .expect_err("sandbox-fatal fake must fail the doctor probe");
    let elapsed = start.elapsed();
    eprintln!("DOCTOR-SANDBOX-PROOF elapsed={elapsed:?} err={err}");
    assert!(
        elapsed < Duration::from_secs(5),
        "probe fails fast: {elapsed:?}"
    );
    assert!(
        matches!(err, PrimeCortexError::Tool(_)),
        "probe failure is a tool-classified error: {err:?}"
    );
    let text = err.to_string();
    assert!(
        text.contains("only when the container/VM itself is your isolation boundary"),
        "doctor shows the classified hint: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Doctor probe against a fake that serves `/json/version` on the
/// port it was given in argv (TCP mode) or answers
/// `Browser.getVersion` over fds 3/4 (pipe mode, the default):
/// ok with a small latency.
#[cfg(unix)]
#[tokio::test]
async fn doctor_probe_serves_version_ok() {
    let dir = fake_dir("doctor-serving");
    std::fs::write(
        dir.join("pipe_server.py"),
        "import os, json\n\
         r = os.fdopen(3, 'rb', buffering=0)\n\
         w = os.fdopen(4, 'wb', buffering=0)\n\
         while True:\n\
         \x20   buf = b''\n\
         \x20   while b'\\x00' not in buf:\n\
         \x20       chunk = r.read(1)\n\
         \x20       if not chunk:\n\
         \x20           raise SystemExit(0)\n\
         \x20       buf += chunk\n\
         \x20   msg = json.loads(buf.rstrip(b'\\x00').decode())\n\
         \x20   resp = {'id': msg.get('id'), 'result': {'Browser': 'FakeChromium', 'Protocol-Version': '1.3'}}\n\
         \x20   w.write(json.dumps(resp).encode() + b'\\x00')\n\
         \x20   w.flush()\n",
    )
    .expect("write pipe server");
    std::fs::write(
        dir.join("version_server.py"),
        "import sys\n\
         from http.server import BaseHTTPRequestHandler, HTTPServer\n\
         port = int(sys.argv[1])\n\
         class Handler(BaseHTTPRequestHandler):\n\
         \x20   def do_GET(self):\n\
         \x20       body = b'{\"Browser\": \"FakeChromium\", \"Protocol-Version\": \"1.3\"}'\n\
         \x20       self.send_response(200)\n\
         \x20       self.send_header('Content-Type', 'application/json')\n\
         \x20       self.send_header('Content-Length', str(len(body)))\n\
         \x20       self.end_headers()\n\
         \x20       self.wfile.write(body)\n\
         \x20   def log_message(self, *args):\n\
         \x20       pass\n\
         HTTPServer(('127.0.0.1', port), Handler).serve_forever()\n",
    )
    .expect("write version server");
    let script = write_executable(
        &dir,
        "fake-chromium",
        "#!/bin/sh\n\
         for a in \"$@\"; do case \"$a\" in --remote-debugging-pipe) exec python3 \"$(dirname \"$0\")/pipe_server.py\";; --remote-debugging-port=*) port=\"${a#--remote-debugging-port=}\";; esac; done\n\
         exec python3 \"$(dirname \"$0\")/version_server.py\" \"$port\"\n",
    );
    let elapsed = probe_chromium_binary(&script, Duration::from_secs(10))
        .await
        .expect("serving fake must pass the doctor probe");
    assert!(
        elapsed < Duration::from_secs(10),
        "probe answered within budget: {elapsed:?}"
    );
    eprintln!("DOCTOR-OK-PROOF elapsed={elapsed:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Doctor report against a sandbox-fatal fake that also dumps
/// backtrace frames: the report carries the classified hint and
/// the single FATAL line for the short doctor line, while the
/// full `problem` text (tool errors) keeps status + tail.
#[cfg(unix)]
#[tokio::test]
async fn doctor_report_for_sandbox_fake_carries_hint_and_fatal_line_only() {
    let dir = fake_dir("doctor-report-sandbox");
    let script = write_executable(
        &dir,
        "fake-chromium",
        "#!/bin/sh\n\
         echo 'FATAL:content/browser/zygote_host/zygote_host_impl_linux.cc:144] No usable sandbox! Update your kernel' >&2\n\
         echo '#6 0x00007f00deadbeef chrome+0x1234' >&2\n\
         echo '#7 0x00007f00deadbeef chrome+0x5678' >&2\n\
         exit 134\n",
    );
    let report = chromium_doctor_report_for(script).await;
    eprintln!(
        "DOCTOR-LINE-EXAMPLE hint={:?} stderr_line={:?}",
        report.hint, report.stderr_line
    );
    let hint = report.hint.expect("hint present for sandbox fatal");
    assert!(
        hint.contains("Chromium has no usable sandbox"),
        "classified hint: {hint}"
    );
    assert_eq!(
        report.stderr_line.as_deref(),
        Some(
            "FATAL:content/browser/zygote_host/zygote_host_impl_linux.cc:144] \
             No usable sandbox! Update your kernel"
        ),
        "single most relevant stderr line, no backtrace frame"
    );
    let problem = report.problem.expect("full problem retained");
    assert!(problem.contains("exited"), "status kept: {problem}");
    assert!(
        problem.contains("#6 0x00007f00deadbeef chrome+0x1234"),
        "full tail keeps frames for tool errors: {problem}"
    );
    assert!(report.binary.is_some());
    assert!(report.elapsed.is_none());
    let _ = std::fs::remove_dir_all(&dir);
}
