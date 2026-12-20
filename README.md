# Seadive

[![CI](https://github.com/pagebook1/seadive/actions/workflows/ci.yml/badge.svg)](https://github.com/pagebook1/seadive/actions/workflows/ci.yml)

Seadive is an independent, open-source alternative to Skydive for macOS. Type a request in the floating command bar or speak it. Seadive opens known apps, links and searches directly. For more involved tasks it can use your signed-in Claude Code CLI to plan desktop actions.

## First launch

Open **Permissions & Setup** from the menu bar or **Settings → Review Setup**. The checklist opens automatically on first launch. You can finish later and return without resetting permissions.

1. Open **Accessibility** and **Screen Recording**. Turn on Seadive in each list. If it is missing, drag the app icon from the floating panel into the list where supported. You can also click **+** and select the installed Seadive.app. **Show in Finder** locates that exact copy. Restart Seadive if macOS asks.
2. Choose **Allow** for Microphone and Speech Recognition to enable voice. After a denial, use **Settings** to change access. Input Monitoring is optional for the global double-Escape stop shortcut.
3. Check **Claude Code CLI**. If missing, use the installation guide. Run `claude auth login` in Terminal to sign in, then choose **Check sign-in**. Desktop control uses Sonnet 5.5 by default and can send screenshots to Claude. Direct shortcuts work without a Claude account.

Drag requires a bundled .app. A development executable can still request permission via macOS.

When Chrome is selected or is the default browser, Seadive can reuse its active normal tab for the same host or a blank page. macOS may ask for Automation permission. Select **System Settings → Privacy & Security → Automation** to manage it. Say “In the current Chrome tab, go to GitHub” to switch sites in place. If no suitable tab is available, this explicit request stops. Use “In a new Chrome tab, go to GitHub” for a separate tab. “In Chrome, search for jackets” uses the visible page through the desktop planner.

## Try it

| Request | What happens |
| --- | --- |
| `Go to GitHub and search for ocean_v2` | Opens GitHub search results in your default browser |
| `Open GitHub rust-lang/rust` | Opens the repository directly |
| `Open Chrome and go to YouTube and search for ocean waves` | Opens one results URL in Chrome |
| `Search Google Maps for Central Park` | Opens a map search |
| `Go to YouTube and look for the trending videos` | Opens [YouTube Charts](https://charts.youtube.com/) for category rankings. A topic such as “trending fishing videos” stays a search. |
| `Open Gmail drafts` | Opens the drafts view |
| `Launch Calculator` | Opens the app through macOS |
| `Look up tide times in Santa Cruz` | Opens a Google search |

Choose **New task** from the menu bar for typed input. Tap **Option + Space** to toggle live listening or hold it for push-to-talk. You can change the shortcut in Settings. Use **Stop** or press Escape twice to interrupt desktop automation. A link already handed to your browser cannot be recalled.

## Build from source

Use a Mac with Xcode command line tools and stable Rust. The app targets macOS 14 or newer. Optional Swift helpers need macOS 26 and Xcode 26 with Swift 6.2. See [Contributing](CONTRIBUTING.md) for the full test matrix.

```sh
git clone https://github.com/pagebook1/seadive.git
cd seadive
cargo test --workspace --locked
cargo run --locked -p updraft-app
```

The internal crate names and data directory retain the original Updraft name for compatibility. This is a development build. Review the source before granting permissions. For planned tasks install Claude Code and sign in separately. Seadive does not need an API key.

## Short-term memory

Try “Go to my GitHub profile ocean-user and search for Seadive”, then “Search YouTube for trending fishing videos”, then “Search GitHub for Seadive under my name”. The last command searches repositories owned by ocean-user. “Go back to YouTube” reopens the last eligible YouTube destination. “Do that again” repeats the latest remembered link.

Successful direct launches can supply one recent destination per site, up to 12 sites. The GitHub username comes from an explicit profile command. Both expire after 15 minutes and reset on quit. Say or type “clear task memory” to forget them immediately. Deleting a history entry or clearing history also resets this context. Clearing memory leaves saved history and pronunciation files intact. Seadive does not resume arbitrary desktop workflows or inspect which browser account is signed in.

## Voice and privacy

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

Aliases apply to exact spoken GitHub search terms only. Use fictional names in bug reports. A direct search sends the query to the selected site through your browser. History and optional thumbnails stay in the local data directory. Planned tasks can transmit screenshots and instructions to Claude, and Accessibility permission allows keyboard and pointer input. Keep sensitive windows closed and confirmations enabled.

For a local speech test, supply a 16 kHz mono 16-bit PCM WAV of a GitHub search. The test checks the destination without opening a browser by default.

```sh
SEADIVE_WAV=/path/to/test.wav SEADIVE_QUERY=ocean_v2 cargo test --locked -p updraft-app --test speech_replay -- --ignored --nocapture
```

To check another site, use `SEADIVE_EXPECT_URL` instead of `SEADIVE_QUERY`. The test compares the generated URL without launching a browser. For example, use `https://www.youtube.com/results?search_query=ocean%20waves` for “Go to YouTube and look up ocean waves”.

## Community

See the [architecture](docs/ARCHITECTURE.md), [contribution guide](CONTRIBUTING.md) and [security policy](SECURITY.md). Please report vulnerabilities privately. Seadive is unaffiliated with Skydive and uses original artwork and code.

[MIT license](LICENSE)
