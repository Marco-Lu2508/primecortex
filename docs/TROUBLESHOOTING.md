# Troubleshooting

## Browser does not start in a container

Symptom: `browser.fetch`, `browser.open`, the Live Browser, or
`primecortex doctor` reports that Chromium exited before its
debugging endpoint answered, with exit status 134 and a hint like:

> Chromium has no usable sandbox in this environment (typical in
> containers without unprivileged user namespaces). Fix: enable user
> namespaces, or run the browser as root inside the container, or
> set PRIMECORTEX_CHROMIUM_NO_SANDBOX=1 only when the
> container/VM itself is your isolation boundary.

The error also includes the last part of Chromium's own stderr
(FATAL … No usable sandbox!), so the cause is never a bare timeout
any more. PrimeCortex never adds `--no-sandbox` automatically: the
flag is passed only when running as root (Chromium's sandbox
cannot engage for root either) or when you explicitly opt in.

Fixes, in order of preference:

1. Enable unprivileged user namespaces for the container (the
   usual Docker/Kubernetes default seccomp and namespace setup is
   what blocks Chromium's sandbox for non-root users).
2. Or run the browser process as root inside the container.
3. Or, only when the container/VM itself is your isolation
   boundary, opt in explicitly:

   ```sh
   PRIMECORTEX_CHROMIUM_NO_SANDBOX=1 primecortex doctor
   ```

Run `primecortex doctor` to check this environment directly: its
`browser:` line reports the binary it found, then makes one real
headless launch with the production argv and prints `ok (<ms>)`,
or the classified hint above when the launch fails.

Other launch failures are classified the same way:

- **Missing system library** — Chromium's stderr says
  `error while loading shared libraries: <library>: …`; install
  the package providing the named library, then retry.
- **No display** — `Missing X server` / `cannot open display`:
  run headless, set `DISPLAY` to a running X server, or start
  Xvfb and set `DISPLAY` (for example `DISPLAY=:99`).
- **Chromium not found** — set `PRIMECORTEX_CHROMIUM=/path/to/chromium`
  to a local Chromium/Chrome binary.

## Browser language

The browser's language (`--lang` and `Accept-Language`) follows
the operator, resolved in this order:

1. `PRIMECORTEX_BROWSER_LANG` (for example `fr-FR`),
2. the configured UI language in `<data_dir>/harness.json`,
3. `LC_ALL`, then `LANG` (POSIX forms such as `de_DE.UTF-8`
   become `de-DE`),
4. `en-US`.

Tags are validated as plain BCP-47 (ASCII letters/digits/hyphen,
at most 35 characters); anything else is ignored and resolution
falls through to the next source, ending at `en-US`. The
`Accept-Language` list is `<tag>,<primary>;q=0.9,en-US;q=0.8,en;q=0.7`
with duplicates removed — for `en-US` that is `en-US,en;q=0.9`.
