---
name: Fusebox dashboard
description: A calm warm near-black panel for an AI proxy that says in words what is going on.
colors:
  bg: "#0e0e0c"
  surface: "#151513"
  surface-pop: "#1a1a17"
  surface-inset: "#11110f"
  row-hover: "#1c1b18"
  row-fresh: "#221d12"
  ctl-hover: "#211f1c"
  icon-hover: "#1f1e1b"
  pal-active: "#26241f"
  seg-on: "#2e2c27"
  line: "#282722"
  line-soft: "#201f1b"
  line-strong: "#3b3832"
  line-hover: "#4a4740"
  card-hover: "#3d3b35"
  track: "#2b2a26"
  fg: "#f2efe8"
  fg-2: "#bdb8ad"
  fg-3: "#928c80"
  idle: "#55524b"
  bar: "#3a3833"
  meter: "#d9d4c8"
  brand: "#F3B52F"
  mark: "#F3B52F (light #a87000)"
  need-bg: "#25161a"
  ok: "#4ade80"
  warn: "#fbbf24"
  err: "#fb7185"
  warn-line: "#4a3f22"
  err-line: "#4a2a30"
  err-field: "#7a3440"
  err-btn-line: "#3a2328"
  err-hover: "#1f1414"
typography:
  body:
    fontFamily: "IBM Plex Sans"
    fontSize: "14px"
    fontWeight: 400
    lineHeight: 1.45
  small:
    fontFamily: "IBM Plex Sans"
    fontSize: "12.5-13px"
    fontWeight: 400
  page-title:
    fontFamily: "IBM Plex Sans"
    fontSize: "26px (phone 23px)"
    fontWeight: 600
    letterSpacing: "-0.015em"
  section-title:
    fontFamily: "IBM Plex Sans"
    fontSize: "16px"
    fontWeight: 600
  part-title:
    fontFamily: "IBM Plex Sans"
    fontSize: "14px"
    fontWeight: 600
  figure:
    fontFamily: "IBM Plex Sans"
    fontSize: "30px on Home, 48px on Activity"
    fontWeight: 600
    letterSpacing: "-0.02em"
  data:
    fontFamily: "DM Mono"
    fontSize: "12-14px"
    fontWeight: 400
rounded:
  bar: "3px"
  tag: "4-5px"
  control: "7px"
  segmented: "8px"
  card: "10px"
  switch: "12px"
spacing:
  page: "32px clamp(20px, 3vw, 36px) 72px, at most 1080px wide (phone 18px 16px 32px)"
  section-gap: "28px (phone 24px)"
  row: "13px 16px"
components:
  button:
    borderColor: "{colors.line-strong}"
    textColor: "{colors.fg}"
    rounded: "{rounded.control}"
    height: "34px (phone 42px)"
  button-primary:
    backgroundColor: "{colors.fg}"
    textColor: "{colors.bg}"
    hoverBackground: "#ffffff"
  input:
    backgroundColor: "{colors.bg}"
    borderColor: "{colors.line-strong}"
    typography: "{typography.data}"
    height: "34px"
  panel:
    backgroundColor: "{colors.surface}"
    borderColor: "{colors.line}"
    rounded: "{rounded.panel}"
  code-block:
    backgroundColor: "{colors.bg}"
    textColor: "{colors.fg-2}"
    rounded: "{rounded.control}"
    padding: "14px 16px"
---

## Overview

Fusebox says in words what is going on, and keeps the numbers one step behind. The first line of Home answers "is anything wrong?"; every limit says what is left and whether it will last. Surfaces are warm near-black, text is warm off-white, and hierarchy comes from size and weight, not from capitals or colour.

Three rules decide where something goes:

1. **A setting lives with the thing it changes.** A budget is on its client, a fallback on Models, an account's order on the account. Settings holds what is left.
2. **Every detail opens in the same side panel,** over whatever page is open, with Back when one opened from another.
3. **The answer first.** "Runs out about Mon 14:00", then the percentage, then the chart.

Mode: Operate. Familiar controls, tabular numbers, keyboard shortcuts.

## Words

Plain short English in sentence case. Say what happens to the person ("It takes no work until you sign in again"), not how it works inside. Common words over trade words: conversation (session), limit (quota window), pause (cooldown), address (endpoint), fallback (model group), used up (exhausted). The configuration's own names still find a setting in search. No capitals for labels, no exclamation marks, one idea a sentence. A forecast always says "likely" or "about", and is never written to the cent.

## Colors

- `bg` for the page, the rail and code. `surface` for cards and the side panel; `surface-pop` for search and tooltips.
- Text: `fg` for what matters, `fg-2` for sentences, `fg-3` (at least 4.5:1) for labels and times. Never dimmer than `fg-3` for text.
- State: `ok`, `warn` (paused, will run out, low), `err` (signed out, failed, used up). Dots, short words and bars, never large fills. One exception: the list of what needs you sits on `need-bg`.
- `brand` amber is the fuse. `mark` is the same amber where it has to be readable as text or a line (darker in light mode): the icon of the page you are on, forecasts, the selected part of a chart. Not for decoration or body text.
- Providers are identified by their real logos (`ui/logos.svg`, LobeHub Icons, MIT) through `<use>`; one-colour marks take `fg`.

## Typography

Self-hosted from `ui/fonts/` (latin subset, SIL OFL 1.1), served at `/ui/fonts/*` with no external requests. IBM Plex Sans for everything people read; DM Mono for data a person copies or compares character by character: the address, keys, model ids, session ids, paths, YAML. `font-variant-numeric: tabular-nums` everywhere.

## Layout

A rail at the left (220px; 88px with icons above short names between 760 and 1099px) holds the wordmark, **Find anything** (⌘K), the five pages, the Fusebox address with Copy, the connection, refresh and the privacy toggle. On phones it becomes a 52px header (wordmark, search, refresh, privacy) and a tab bar at the bottom. The page is one column, at most 1080px.

- **Home** (`#/home`): the sentence, the live line, what needs you, Subscriptions, the question to turn on notifications, Today, API keys and other accounts. No primary button: connecting an account is a link under the list, in search, and `C`. The first day shows two steps instead.
- **Clients** (`#/clients`): who uses Fusebox, what each costs, its budget.
- **Models** (`#/models`): fallbacks, the rule in words, every model.
- **Activity** (`#/activity`, `#/requests`): cost and speed, or requests.
- **Settings** (`#/settings`): one page with its own search; what most people never need is folded under Advanced.

Panels have addresses too: `#/accounts/<id>`, `#/clients/<id>`, `#/models/<id>`. Addresses from before the redesign keep working.

## Elevation & Depth

Flat. Cards are `surface` with a 1px `line`. The only shadow is on floating layers (search, tooltips). Scrims are `rgba(0,0,0,.55)` to `.6`. No gradients, glows or coloured side borders.

## Components

- **Limit** (`limitHTML`). "45% left · resets Wed 00:50", a 12px bar of twenty blocks, then what is likely. In an account's panel, bright blocks are likely left at the reset and faded ones likely used before then, with a legend under the limits; without a forecast, or when it will run out, all that is left is bright. In the list all that is left is always bright and there is no third line: "runs out Mon" takes the place of the reset, and a time more than half a day away is only its day. Anything above nothing lights at least one. A client's budget uses the same blocks. On a phone the limits of an account are stacked, each over the whole width, and a plan without a 5-hour limit has no line for it. The bar turns `warn` when under 15% is left and `err` when used up; the "runs out" note still takes `warn` when the forecast says it won’t last. The full reset time is in the tooltip, and in the panel the range too. Both limits of a subscription always show, side by side; limits for one model show when asked for, or by themselves once they run low.
- **Chart over time** (`timeChartHTML`). Known in `fg`, likely dashed in `mark` with its range as a band, a usual day in `line-hover`, a dotted line at now. Pointer and arrow keys read it out.
- **Needs you.** Only what waits for a person: signed out, on hold, out of credit, failing, a spent budget. Each has one button that starts solving it, and × hides it until it is solved. A pause that ends by itself and a limit that will run out are not listed; the account's row says so. Their number is on Home's tab and on an installed app's icon. On a phone they fold into one line, so the subscriptions stay in view.
- **Account row.** Logo, name, plan, then its state only when that isn't simply "ready"; the whole row opens the panel. A row's order is Runs out first, Weekly reset first or My order.
- **Side panel** (`SIDES` in `ui/home.js`). 480px, the full screen on a phone. Title and Close stay; the content scrolls. The things people come for are open, the rest is folded (`foldHTML`) and stays as they left it. Esc goes back, then closes; Tab stays inside. Live updates repaint its content without moving it.
- **Search.** Pages, things to do, accounts, clients, models and every setting, by new and old names; punctuation doesn't matter.
- **Save bar.** Appears only when something changed: See changes, Undo, Save.
- **Segmented control, chips, switch, buttons.** As in `ui/style.css`; one primary (off-white) button per page at most, none on Home.
- **Privacy.** Emails read `••••••@••••••`, key ends `••••…••••`; copy buttons still copy the real value. Anything that shows a name has to respect it, toasts and tooltips too.

## Light

The same in daylight, chosen by the system or in Settings (`html[data-theme]`): `bg` #f6f4ef, `surface` #fcfbf8, `fg` #1b1a17, darker state colours, `mark` #a87000. Charts take darker tones (`data-shade="light"`).

## Do's and Don'ts

- Do show the time until something comes back, and the day with it when it isn't today.
- Do show clock times in the browser's time zone on a 24-hour clock, whatever the locale (`hourCycle: 'h23'`, or `en-GB`); take time input as HH:MM text, since native time pickers can show AM/PM.
- Do give every control a visible 2px focus ring (`line-hover`) and 44px touch targets on phones.
- Do set text fields to 16px on touch screens (`pointer: coarse`); iOS zooms into smaller ones, and in an installed app the zoom can stick.
- Do repaint only the part that changed: never move what someone is reading or wipe what they are typing.
- Don't combine a provider's subscriptions into one forecast; each account has its own.
- Don't use monospace for prose or labels, or colour for anything but state, provider logos and forecasts.
