# PrimeCortex web UI design system (source of truth)

The stylesheet head in `crates/primecortex-cli/src/web/ui/css/theme.css` points
here. Older sheets (`app.css`, `css/components.css`, `css/views.css`,
`css/overrides.css`) stay below the token layer and keep working through the
aliases listed at the end; do not rename tokens without updating every sheet
and the palettes in `js/themes.js` and `js/settings-ui.js`.

## Identity

PrimeCortex is a pure-Rust agent harness. The accent is oxidised copper: the
colour of worked metal on a Rust engine, darkened for paper and lightened for
obsidian. Signal colours (green, amber, red) mean ok / warn / error only and
never decorate.

## Palette

### Dark — matte obsidian (default)

| Token | Value | Role | Contrast |
|---|---|---|---|
| `--bg` | `#0f0f11` | canvas | — |
| `--bg-rail`, `--bg-drawer` | `#131316` | sidebar | — |
| `--bg-panel` | `#121215` | recessed panel | — |
| `--bg-elev`, `--bg-menu` | `#18181c` / `#1e1e23` | composer, menus | — |
| `--text` | `#f2f2f5` | primary text | 17.1:1 on `--bg` |
| `--text-dim` | `#aeaeb8` | secondary text | 8.7:1 on `--bg` |
| `--muted` | `#8b8b98` | timestamps, placeholders | 5.7:1 on `--bg`, 5.5:1 on rail |
| `--primary`, `--accent` | `#d97a4a` | oxidised copper, lightened | 6.0:1 with `--on-accent` |
| `--primary-hover` | `#e58c5c` | hover | 7.3:1 with `--on-accent` |
| `--on-accent` | `#200f06` | text on primary fills | AA pass |
| `--border` | `rgba(255,255,255,0.075)` | hairlines | — |
| `--border-strong` | `rgba(255,255,255,0.14)` | stronger hairlines | — |
| `--success` (`--green`) | `#4ade80` | ok signal only | — |
| `--warning` | `#e5c07b` | warn signal only | — |
| `--danger` (`--red`) | `#f87171` | error signal only | — |

### Light — warm paper

| Token | Value | Role | Contrast |
|---|---|---|---|
| `--bg` | `#faf9f5` | canvas | — |
| `--bg-rail`, `--bg-drawer` | `#f0eee6` | sidebar | — |
| `--bg-panel` | `#f4f2eb` | recessed panel | — |
| `--bg-elev`, `--bg-menu` | `#ffffff` | composer, menus | — |
| `--text` | `#22201c` | primary text | 15.4:1 on `--bg` |
| `--text-dim` | `#524f48` | secondary text | 7.8:1 on `--bg` |
| `--muted` | `#6b675e` | timestamps, placeholders | 5.4:1 on `--bg`, 4.9:1 on rail |
| `--primary`, `--accent` | `#a94f28` | oxidised copper, deepened | 5.5:1 with `--on-accent` |
| `--primary-hover` | `#9a4a24` | hover | 6.2:1 with `--on-accent` |
| `--on-accent` | `#ffffff` | text on primary fills | AA pass |
| `--border` | `rgba(42,37,29,0.10)` | hairlines | — |
| `--border-strong` | `rgba(42,37,29,0.18)` | stronger hairlines | — |
| `--success` (`--green`) | `#15803d` | ok signal only | 4.8:1 on `--bg` |
| `--warning` | `#92600a` | warn signal only | — |
| `--danger` (`--red`) | `#dc2626` | error signal only | 4.6:1 on `--bg` |

Primary CTAs (send button in ready state, `.btn.accent`) use
`--primary` with `--on-accent` and pass WCAG AA (>= 4.5:1) in both themes.
Soft tints derive from the accent, never hardcode a hue:
`--accent-soft: color-mix(in oklab, var(--primary) 16%, transparent)`.

Extra community presets in `js/themes.js` (Tokyo, Mocha, Gruvbox, Mono)
keep their own surfaces and accents (each passes the same AA pairs on
its own canvas, pinned by `tests/theme-model.test.mjs`).

## Theme model (one state, three axes)

- **Preset** — a surface palette, always dark or always light:
  Obsidian / Paper Light / Tokyo Night / Catppuccin Mocha /
  Gruvbox Dark / Monochrome (`data-preset` on `<html>`, surfaces set
  inline by `js/themes.js`).
- **Mode** — Dark / Light / System. Non-system modes pick the default
  preset for that mode (Dark → Obsidian, Light → Paper Light);
  System follows `prefers-color-scheme` live and also picks that
  mode's default preset. Picking a preset directly pulls a
  non-system mode to the preset's scheme.
- **Accent** — optional override layered on top
  (`data-accent="emerald|cobalt|violet|rose"`; absent = the preset's
  own accent). Accent pairs live in `css/theme.css` per scheme
  (`:root[data-accent=x]` and `:root[data-theme=light][data-accent=x]`,
  mirrored in `js/theme-model.js` `ACCENT_PRESETS`): dark pairs are
  lightened, light pairs deepened, and every pair passes AA both as
  on-accent text and as accent-as-text on every preset canvas of its
  scheme. JS never writes accent variables inline when an override is
  active (inline would beat the CSS pairs and flatten the presets).

Persistence is single-source: `theme_mode` + `theme_preset` +
`accent_color` in `app-settings.json`, written by
`POST /api/settings/theme` (partial) or the full settings save.
Both controls (sidebar preset popover and the Settings
mode/preset/accent selects) read and write the same state through
`applyThemeState` in `js/themes.js`, so they can never disagree.
Boot applies a guarded localStorage *cache* first (no flash on
reload) and then reconciles with the server store; all storage
access goes through `safeLocalGet`/`safeLocalSet` in `js/state.js`,
so a denied-storage document still themes correctly from the server.
Legacy migration: old `theme: dark|light|system` becomes the mode,
the old `"amber"` accent (the former single-valued default
override) becomes no override, and a missing preset becomes the
mode default (`AppSettings::load` + `normalize_theme_fields`).

## Typography (self-hosted, same-origin only)

- Sans: Inter (400/450/500/600), system fallbacks after it.
- Mono: JetBrains Mono for code, tool cards, timestamps.
- Serif: Newsreader is available for long-form reading; chrome stays sans.
- Scale: 11px meta, 12px small, 12.5px controls, 13px body-in-chrome,
  14px messages, 20px page titles, 27px empty-state greeting.
- Sentence case labels; no uppercase letter-spaced eyebrows, no
  middle-dot meta strings, no emoji icons (inline 1.75px SVGs).

## Spacing, radii, elevation, motion

- 8px grid: `--space-1` 4, `--space-2` 8, `--space-3` 12, `--space-4` 16,
  `--space-6` 24, `--space-8` 32, `--space-10` 40.
- Radii: controls 8px, panels 12px, composer 18px, pills 999px.
  Round send/stop buttons are true 32px circles and stay out of any
  superellipse `@supports` list.
- Elevation only where it means something: menus/popovers, modals, and the
  composer while focused. Flat rows divide by hairlines, not shadows.
- Motion tokens: `--motion-fast` 120ms, `--motion-med` 180ms, ease-out.
  No decorative animation without a user trigger; one global
  `prefers-reduced-motion` switch in `css/theme.css` disables transitions
  and animations. Theme switches are atomic (`.theme-switching` kills
  transitions for two frames, Pitfall 29).

## Layout rules

- One collapsible sidebar, 244px (token `--sidebar-w`), with quiet relative
  times (`now`, `18m`, `2h`, `3d`) that swap for rename/delete on hover.
  Settings and Workspace replace it with their own subnav (`display: none`
  on the drawer, never a 0px grid track).
- Reading column: `--reading-width` 688px, shared by transcript, composer
  and empty state; `scrollbar-gutter: stable` on transcript and composer.
- Split pane sits beside the chat (Browser, Terminal, Seite, Git & Files),
  resizable, with a fullscreen toggle; no permanent overlay covers page
  content. The agent cursor shows during browser actions.
- Composer: approval-mode chip directly beside `+`, model picker grouped
  by provider, round 32px send/stop circles with SVG icons. JS never
  writes button text over the send/stop SVGs, only `title`/`aria-label`.
- Final assistant answer renders below tool cards; thinking is a
  collapsible block; an unclean turn end always leaves a clear system line.
- Empty state is calm: emblem, one sans heading, floating composer.
  Quick-action rows and keyboard hint lines stay hidden.
- Settings are list-first (provider/MCP/plugin/skill catalogues with
  inline search), one subnav, modals with real `<label>`s and
  `max-height: calc(100vh - 32px)`, controls at `--control-h` (34px;
  ghost and icon-only toolbar buttons stay 28px).
- Native `<select>`s get `appearance: none` plus an SVG chevron.
  No raw markdown backticks in `textContent` hints.

## Aliases (old names older sheets and JS still use)

`--accent` = `--primary`, `--accent-hover` = `--primary-hover`,
`--accent-soft` = `--primary-soft`, `--on-accent` = `--on-primary`,
`--bg-2`/`--bg-surface`/`--surface` = `--bg-elev`,
`--text-2` = `--text-dim`, `--text-3` = `--muted`,
`--green` = `--success`, `--red` = `--danger`.
`js/themes.js` `applyWebTheme`/`applyThemeState` sets `--on-accent`,
`--accent-soft` and the `--primary` family inline only from the active
preset table, and removes them when an accent override is active so
the CSS `[data-accent]` pairs govern. `js/settings-ui.js` never
writes accent variables. Inline style beats this sheet, so the JS
tables and the CSS pairs are part of the design system, not an
afterthought (tests/theme-model.test.mjs pins all three together).
