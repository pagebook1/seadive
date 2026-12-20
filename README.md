# Seadive

[![CI](https://github.com/pagebook1/seadive/actions/workflows/ci.yml/badge.svg)](https://github.com/pagebook1/seadive/actions/workflows/ci.yml)

Seadive is an independent, open-source alternative to Skydive for macOS. Type a request in the floating command bar or speak it. Seadive opens known apps, links and searches directly. For more involved tasks it can use your signed-in Claude Code CLI to plan desktop actions.

## First launch

Open **Permissions & Setup** from the menu bar or **Settings → Review Setup**. The checklist opens automatically on first launch. You can finish later and return without resetting permissions.

For a first test, choose **Finish later**, then **New task** from the menu bar and type `Launch Calculator`. Direct shortcuts work without a Claude account. Return to setup to enable the features you want.

1. **Desktop control** needs Accessibility for input and Screen Recording to see the screen. Open each list from setup and turn on Seadive. If it’s missing, drag the icon from the setup panel into the list where supported. This native drag offers the running `Seadive.app` bundle. You can also choose **Show in Finder** to locate that copy and add it with **+**. Click **Check again** and restart if macOS asks. A bare `cargo run` executable can request permissions but has no app bundle to drag.
2. **Voice** needs Microphone and Speech Recognition. Choose **Allow** for both. After a denial, use **Settings** to change access. Input Monitoring is optional for the global double-Escape stop shortcut.
3. **Planning** uses the signed-in Claude Code CLI. Choose **Install guide** if it’s missing, run `claude auth login` in Terminal, then choose **Check sign-in**. Settings defaults to Sonnet 5.5 and also offers Haiku 5.5 and Opus 5.5. Sign-in alone doesn’t guarantee your account can use the selected model. Planned tasks can send screenshots to Claude.

## Try it

| Request | What happens |
| --- | --- |
| `Go to GitHub and search for ocean_v2` | Opens GitHub search results in your default browser |
| `Open GitHub rust-lang/rust` | Opens the repository directly |
| `Open Chrome and go to YouTube and search for ocean waves` | Opens one results URL in Chrome |
| `Search Google Maps for Central Park` | Opens a map search |
| `Go to YouTube and look for the trending videos` | Opens the regional [Trending Music Videos chart](https://charts.youtube.com/charts/TrendingVideos). This ranking covers music videos only. |
| `Open Gmail drafts` | Opens the drafts view |
| `Launch Calculator` | Opens the app through macOS |
| `Look up tide times in Santa Cruz` | Opens a Google search |

Choose **New task** from the menu bar for typed input. Tap **Option + Space** to toggle live listening or hold it for push-to-talk. You can change the shortcut in Settings. Use **Stop** or press Escape twice to interrupt desktop automation. A link already handed to your browser cannot be recalled.

### Correct a task while speaking

In live mode, Seadive holds incomplete phrases like “I want you to” for the next part. When it needs clarification, answer within 30 seconds to continue the same session. Say “stop task” to cancel. Repeated waits are limited. If the planner stops returning usable commands, Seadive retries once and reconnects once with the task and recent steps.

For an existing Chrome Workbench terminal, select one command and say “Run this selected command in Chrome Workbench and verify its output.” Seadive checks the source screen before switching. It uses the active matching tab or looks for a single matching tab in normal, visible Chrome windows. Tab selection uses the title and tab identity. Review the connected host and command yourself before requesting execution. A tab title cannot authenticate a server. Chrome Automation access is required. Keep passwords and private keys out of the selected content.

### Ask for a comparison

“Search YouTube for fishing vlogs” opens search results. “Find trending fishing vlogs on YouTube and give me your picks” starts a review. Ask for a count, or Seadive aims for three. It asks the planner to open each video, sample playback and compare views, upload age or chart position. For current topical trends, Seadive looks for uploads from the past week or a current chart position. Topic searches estimate popularity. They do not establish an official ranking.

Seadive checks for distinct titles, changed screenshots during playback and a comparison with numeric evidence. The planner interprets the screen. Ads and other screen changes can still mislead it. Playback can make sound and affect your YouTube watch history. Say “without playing” for metadata only or “results only” for a plain search. A **Partial** answer means the review stopped short. Choose **Full answer** for longer results in History.

### Choose a Chrome tab

When you specify Chrome or it’s your default browser, Seadive can reuse the active tab in a normal window for a blank page or the same host. When Seadive creates a tab, it remembers that tab for up to 15 minutes so corrections can return to it even after switching apps. It checks the Chrome session, normal window, tab and site before reuse. A closed tab, Chrome restart, unrelated site or missing Automation access can prevent reuse. “Clear task memory” also forgets the tab. macOS may prompt for Automation access. You can review it under **System Settings → Privacy & Security → Automation**.

| Request | Behavior |
| --- | --- |
| `In the current Chrome tab, search YouTube for dolphins` | Can replace a different site. Stops if there’s no eligible tab. |
| `Use a new Chrome tab to search YouTube for dolphins` | Opens the results separately. |
| `In Chrome, search for dolphins` | Leaves the site unspecified, so the planner tries the visible page’s search controls. |

### Make an edit in an open document

Try this on a disposable copy. With three designs visible in an editor, ask `In Google Chrome, create another design variation`. The planner is instructed to preserve the originals, create a distinct fourth design in the same document and verify the change. Review the result yourself before saving or sharing. For ideas only, ask `How do I create a fourth design?`

## Build from source

Use a Mac with Xcode command line tools and stable Rust. The app targets macOS 14 or newer. Optional Swift helpers need macOS 26 and Xcode 26 with Swift 6.2. See [Contributing](CONTRIBUTING.md) for the full test matrix.

```sh
git clone https://github.com/pagebook1/seadive.git
cd seadive
cargo run --locked -p updraft-app
```

The internal crate names and data directory retain the original Updraft name for compatibility. This is a development build. Review the source before granting permissions. For planned tasks install Claude Code and sign in separately. Seadive does not need an API key.

### Run the checks

Run the Rust suite from the project root with Python 3 available for helper client tests. The setup UI tests use Node.js and simulate permission changes without prompting macOS.

```sh
cargo test --workspace --locked
node --test tests/onboarding.js
```

The optional `cargo test --locked -p updraft-brain workbench_replay_via_cli -- --ignored` test uses your signed-in Claude Code CLI and synthetic screen data. Its in-memory terminal accepts a fixed echo example and never sends inputs to your desktop.

To check the native drag manually, launch a bundled copy, open **Permissions & Setup**, and drag the icon over a supported permission list. You can cancel the drag with Escape. The simulated tests don’t exercise AppKit or change system permissions.

## Short-term memory

Try “Go to my GitHub profile ocean-user and search for Seadive”, then “Search YouTube for fishing videos”, then “Search GitHub for Seadive under my name”. The last command searches repositories owned by ocean-user. “Go back to YouTube” reopens the last eligible YouTube destination. “Do that again” repeats the latest remembered link.

Successful direct launches can supply one recent destination per site, up to 12 sites. The GitHub username comes from an explicit profile command. Both expire after 15 minutes and reset on quit. Say or type “clear task memory” to forget them immediately. Deleting a history entry or clearing history also resets this context. Clearing memory leaves saved history and pronunciation files intact. Seadive does not resume arbitrary desktop workflows or inspect which browser account is signed in.

## Voice setup

On macOS 26 or later, English push-to-talk can use Apple’s free on-device SpeechTranscriber. To enable it in a local debug build, run the following after building the app. Installation may download English speech assets from Apple.

```sh
swift build --package-path helper -c release --product seadive-speech
helper/.build/release/seadive-speech --install
cp helper/.build/release/seadive-speech target/debug/
```

Live listening uses streaming Apple Speech. Push-to-talk falls back to it if the optional helper is missing, fails or times out. The helper accepts audio through a pipe. To teach profile pronunciations, create `github-profiles.json` in the same data directory as the repository aliases below, for example `{"ocean user one":"oceanuser1"}`. These aliases apply only to spoken profile commands.

Apple Speech processes dictation on device when supported. Seadive corrects common mishearings of GitHub in commands. To teach it a specific repository name, create `~/Library/Application Support/Updraft/github-speech.json` and restart Seadive.

```json
{"ocean v2": "ocean_v2"}
```

Repository aliases apply to exact spoken GitHub search terms only. Use fictional names in bug reports.

## Privacy and desktop control

A direct search sends the query to the selected site through your browser. History and optional thumbnails stay in the local data directory. Planned tasks can transmit screenshots and instructions to Claude, and Accessibility permission allows keyboard and pointer input. Keep sensitive windows closed and confirmations enabled.

## Test voice routing

For a local speech test, supply a 16 kHz mono 16-bit PCM WAV of a GitHub search. The test checks the destination without opening a browser by default.

```sh
SEADIVE_WAV=/path/to/test.wav SEADIVE_QUERY=ocean_v2 cargo test --locked -p updraft-app --test speech_replay -- --ignored --nocapture
```

To check another site, use `SEADIVE_EXPECT_URL` instead of `SEADIVE_QUERY`. The test compares the generated URL without launching a browser. For example, use `https://www.youtube.com/results?search_query=ocean%20waves` for “Go to YouTube and look up ocean waves”.

## Community

See the [architecture](docs/ARCHITECTURE.md), [contribution guide](CONTRIBUTING.md) and [security policy](SECURITY.md). Please report vulnerabilities privately. Seadive is unaffiliated with Skydive and uses original artwork and code.

[MIT license](LICENSE)
