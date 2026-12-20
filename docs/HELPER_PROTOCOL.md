# Updraft helpers: interface spec (v1)

Three small Swift command-line helpers live in `helper/` (one Swift package, three executable targets). The Rust app starts each one as a child process and talks to it with **newline-delimited JSON** on stdin/stdout. Stderr is free-form logging.

They ship inside the app bundle at `Updraft.app/Contents/MacOS/` (Tauri `externalBin`), so macOS privacy permissions (Screen Recording, Accessibility) are attributed to Updraft itself.

## Common rules (all helpers)

- On start, the helper prints exactly one line: `{"ready":true}` or `{"ready":false,"error":"<plain sentence>"}` (then keeps running and answers every request with that error).
- Request: `{"id":<u64>,"op":"<name>", ...fields}` on one line.
- Response: one line, `{"id":<same>,"ok":true, ...fields}` or `{"id":<same>,"ok":false,"error":"<plain sentence>"}`.
- Requests may arrive while an earlier one is still running; responses may come out of order (match by `id`).
- Unknown `op` → `ok:false`. Malformed JSON line → print `{"id":0,"ok":false,"error":"bad request"}` and continue.
- Exit cleanly when stdin closes (EOF).
- No network access. Never print secrets or typed text.

## `updraft-screen`: live screen feed

Args: `--exclude-bundle <bundle id>` (repeatable; Updraft passes `dev.updraft.app`), `--fps <n>` (default 10).

Starts a ScreenCaptureKit `SCStream` of the main display at launch (`SCContentFilter(display:excludingApplications:exceptingWindows:)`, excluding the listed bundle ids), `minimumFrameInterval` = 1/fps, `showsCursor` true. It keeps only the latest frame in memory, and for change detection a 64×40 grayscale thumbnail of every frame with the time it last changed. A frame counts as changed when the mean absolute difference of the thumbnails is over 1.5 (0–255 scale).

Ops:
- `frame` `{path, max_edge?=1280, quality?=0.7}` → writes the latest frame as JPEG (long edge ≤ max_edge) to `path`. Returns `{width, height, display_w_pt, display_h_pt, display_x_pt, display_y_pt, age_ms, changed_ms_ago}`. `width/height` are JPEG pixels; display_* is the main display in global points.
- `settle` `{quiet_ms?=250, max_ms?=2500}` → returns once no change has been seen for `quiet_ms`, or after `max_ms`. Returns `{settled: bool, waited_ms}`.
- `status` → `{fps_measured, frames, last_frame_age_ms}`.

If permission is missing, `ready:false` with error "Screen Recording permission is off for Updraft."

## `updraft-ax`: UI element reader

Ops:
- `snapshot` `{max?=80, budget_ms?=300}` → reads the frontmost app's focused (or main) window through the Accessibility API. For Chrome, Chromium and Electron apps it first sets `AXManualAccessibility` = true on the app element (and `AXEnhancedUserInterface` for others when needed) so web content is exposed. It walks the tree depth-first, stopping at `max` elements or `budget_ms`, and keeps elements that are visible (frame intersects the window), have a non-empty frame and have an actionable role: AXButton, AXLink, AXTextField, AXTextArea, AXSearchField (subrole), AXComboBox, AXCheckBox, AXRadioButton, AXPopUpButton, AXMenuButton, AXMenuItem, AXTab/AXRadioButton in tab groups, AXCell with AXPress, AXDisclosureTriangle, AXSlider. Returns:
  ```
  {app, bundle, pid, window_title,
   focused: {role, subrole, label, secure: bool} | null,
   elements: [{id, role, label, value, x, y, w, h}]}
  ```
  `id` counts from 1 in this snapshot. `label` = AXTitle, AXDescription, AXHelp or AXPlaceholderValue (first non-empty, ≤ 60 chars). `value` = AXValue as text (≤ 60 chars; **empty for secure fields**). x/y/w/h are global screen points (top-left origin).
  The helper remembers the AXUIElement for each id until the next snapshot.
- `press` `{element}` (the element id from the last snapshot; the request's own `id` stays the envelope id) → performs AXPress (AXConfirm for text fields: focuses them by setting AXFocused = true instead) on that element from the last snapshot. Returns `{pressed: bool, x, y, w, h}`. If the action fails, `pressed:false` plus the frame so the caller can click its centre.
- `focused` → `{role, subrole, secure: bool}` for the system-wide focused element (fast, < 20 ms). `secure` is true for AXSecureTextField or subrole AXSecureTextField.

If Accessibility is off, `ready:false` with error "Accessibility permission is off for Updraft."

## `updraft-router`: on-device intent router (Apple Foundation Models)

Uses `SystemLanguageModel.default` with guided generation (`@Generable`). A fresh `LanguageModelSession` per request (no shared history); prewarm a session at launch.

Ops:
- `route` `{text}` →
  ```
  {kind: "open_url" | "open_app" | "web_search" | "complex",
   arg: string,            // full https URL, app name, or search query; "" for complex
   complete: bool,         // false if the text looks cut off mid-sentence ("go to chrome where")
   ms}
  ```
  Rules given to the model: open_url only when the whole request is "go to/open <site>" or "search <site> for <x>" where the site has a known search URL (GitHub `https://github.com/search?q=`, YouTube `https://www.youtube.com/results?search_query=`, Google, Wikipedia, Amazon, Reddit, X/Twitter, LinkedIn, Stack Overflow, npm, crates.io). open_app only for "open/launch/start <app>". web_search for "search (the web/Google) for <x>" and "look up <x>". Anything with several steps, typing into an app, reading or changing what is on screen, clicking, sending, or anything unsure → complex. Spoken names are normalised ("ocean v2" → "ocean_v2" is NOT guessed; keep the user's words). URL-encode queries.
- `prewarm` → `{}`.

If the model is unavailable (Apple Intelligence off, unsupported Mac), `ready:false` with error "On-device model unavailable."

## Rust side: `crates/helper-client`

`HelperProcess::spawn(path, args) -> Result<HelperProcess>` waits up to 5 s for the ready line (error if `ready:false`, carrying its error text). `request(op, fields: serde_json::Value, timeout) -> Result<serde_json::Value>` (returns the response object when ok, `Err` with the helper's error otherwise). It restarts the child once if it died. `find_helper(name)` resolves the binary next to the current executable, then `helper/.build/release/<name>` relative to the workspace (dev builds).
