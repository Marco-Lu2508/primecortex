#!/usr/bin/env bash
# Web UI check (T6-fix E1): syntax-check every UI module, run tsc and
# fail only on runtime-fatal error codes, then run the Node unit tests
# for the DOM-free sanitizers and markdown rendering.
#
# Runtime-fatal codes (undeclared names, assignment to imports, missing
# exports/modules, TDZ/redeclaration, syntax errors) throw or fail to
# link in the browser; the remaining codes (TS2339 properties, TS2345
# args, TS2551 suggestions) are type noise from checking untyped JS.
set -u

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT" || exit 1
UI_JS="$ROOT/crates/primecortex-cli/src/web/ui/js"
UI_TESTS="$ROOT/crates/primecortex-cli/src/web/ui/tests"

fail=0

command -v node >/dev/null 2>&1 || { echo "check-web-ui: node not found in PATH" >&2; exit 1; }
command -v npx >/dev/null 2>&1 || { echo "check-web-ui: npx not found in PATH" >&2; exit 1; }

echo "== node --check on every UI module =="
for f in "$UI_JS"/*.js; do
  if ! node --check "$f"; then
    echo "check-web-ui: syntax error in $f" >&2
    fail=1
  fi
done

echo "== tsc (fatal-code filter) =="
# Callers may preset npm_config_cache to reuse a local typescript
# download; otherwise npx uses its default cache.
TSC_OUT="$(mktemp)"
npx --yes -p typescript@6.0.3 tsc --allowJs --checkJs --noEmit --target es2022 --module esnext --moduleResolution bundler --lib es2023,dom,dom.iterable --skipLibCheck --strict false --noImplicitAny false crates/primecortex-cli/src/web/ui/js/*.js >"$TSC_OUT" 2>&1
FATAL_RE='error TS(2304|2552|2632|2630|2588|2539|2305|2724|2614|2307|2448|2449|2450|2454|2451|2300|1[0-9]{3})'
if grep -E "$FATAL_RE" "$TSC_OUT" >/dev/null 2>&1; then
  echo "check-web-ui: runtime-fatal tsc errors:" >&2
  grep -E "$FATAL_RE" "$TSC_OUT" >&2
  fail=1
else
  echo "check-web-ui: no runtime-fatal tsc errors"
fi
rm -f "$TSC_OUT"

echo "== node --test (crates/primecortex-cli/src/web/ui/tests) =="
# Pass the files, not the directory: Node 24 (CI) treats a directory
# argument as a single test file and fails; newer Node expands it.
if ! node --test "$UI_TESTS"/*.test.mjs; then
  fail=1
fi

if [ "$fail" -ne 0 ]; then
  echo "check-web-ui: FAILED" >&2
  exit 1
fi
echo "check-web-ui: OK"
