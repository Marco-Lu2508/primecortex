use super::probe::probe_chromium_binary;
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
/// port it was given in argv: ok with a small latency.
#[cfg(unix)]
#[tokio::test]
async fn doctor_probe_serves_version_ok() {
    let dir = fake_dir("doctor-serving");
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
         for a in \"$@\"; do case \"$a\" in --remote-debugging-port=*) port=\"${a#--remote-debugging-port=}\";; esac; done\n\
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
