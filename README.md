<p align="center"><img src="assets/AppIcon.png" width="112" alt=""></p>

# Rusty Spotlight

<p align="center"><a href="https://blackkspydo.github.io/rusty-spotlight/"><img src="assets/demo-poster.png" width="720" alt="Rusty Spotlight's glass panel with a list of apps, coloured shapes bending through the glass behind it"></a></p>

<p align="center"><b><a href="https://blackkspydo.github.io/rusty-spotlight/">▶ Watch the demo (34 s) on the website</a></b><br><sub>Opening spring, the glass taking each app's colours (Spotify, Chrome, Safari, Maps, Photos), the list springing open, a sum, currency, the time in Tokyo, units and Command-K. Recorded live with <code>scripts/record-demo.swift</code>, glass colour at Strong.</sub></p>

A fast Spotlight replacement for macOS, written in Rust. It looks and moves like Spotlight, on the same Liquid Glass, but only searches what you ask it to:

- **Apps:** type a few letters and press Return. It learns which results you pick.
- **Quit apps:** `quit` lists the open apps, one row each (Quit Google Chrome, Quit Safari…), then Quit All Apps. `quit chrome` narrows it, `quit all` leaves only the last row, and `force quit` does the same without letting apps ask about unsaved changes. Finder is never quit.
- **Calculator:** `12*7`, `15% of 2400`, `2400 + 18%`.
- **Currency:** `100 usd to inr`, `$100`, `500 aed`. Rates come from Yahoo Finance and work offline from the cache.
- **Units:** `5 km to mi`, `70kg in lb`, `100 f to c`, `6 ft`.
- **World time:** `time in dubai`, `sydney time`, `3pm ist to sydney`.
- **Websites:** `gh rust-lang/rust`, `yt lofi`, or a bare address such as `github.com`.
- **Files and folders** (off until you switch it on): `file notes` lists files and folders by name; `folder notes` lists folders. Names come from the index macOS already keeps.
- **Clipboard history** (off until you switch it on): `clip` shows recent copies, including images and files. Return puts the selected one back on the clipboard.
- **Ask:** `? how do I untar a file` sends the question to an installed assistant CLI (Claude Code, Codex, or Grok) or on-device Apple Intelligence (`?apple`, or automatically when no CLI is installed) and shows the answer. Pick provider, model, thinking level, and fallback priority in Settings › Plugins › Ask.
- **System Settings:** `bluetooth`, `night shift`, `text replacements`, `tap to click`, `microphone` open that pane, or that section inside it, directly. Results sit among your apps, each with its pane's icon.
- **Command-K:** shows the selected result's other actions: Show in Finder, Copy Path, Quit, Copy Link, Pin, Delete, ask another tool.

Return copies the answer to a sum, conversion or question, and opens a file or folder. Images in the clipboard history are stored on disk, with a small thumbnail kept for the list.

## Install with Homebrew

Version 0.4.2 targets Apple silicon and Intel Macs running macOS 14 (Sonoma) or later. Runtime testing on Sonoma is pending. If you're switching from a source install, run `./scripts/uninstall.sh` from your checkout first to remove its login item.

For a first install, use the project's Homebrew tap.

```sh
brew install --cask blackkspydo/tap/rusty-spotlight
open -a "Rusty Spotlight"
```

Once Homebrew has added the tap and trusted the cask on this Mac, you can install by short name with `brew install --cask rusty-spotlight`.

Press **Option-Space** to open the launcher. To update, run `brew upgrade --cask rusty-spotlight`. To remove the app, run `brew uninstall --cask rusty-spotlight`.

## Source build requirements

- The development build targets **macOS 14 (Sonoma) or later**. Sonoma and Sequoia use native blur. Tahoe and later use Liquid Glass when available.
- **Xcode Command Line Tools,** for the linker and `codesign`. Install them with `xcode-select --install`.
- **Rust,** through [rustup](https://rustup.rs). The repository pins the version in `rust-toolchain.toml`; rustup downloads it on the first build.
- About 1 GB of free disk space for the build folder. The installed app is under 2 MB.

## Install from source

```sh
# 1. Rust, if you don't have it yet
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

# 2. The code
git clone https://github.com/blackkspydo/rusty-spotlight.git
cd rusty-spotlight

# 3. Build it, install it, and start it
./scripts/install.sh
```

The first build downloads the dependencies and takes a minute or two. The script then:

- puts **Rusty Spotlight.app** in `/Applications`, signed for this Mac only;
- adds a login item (a LaunchAgent at `~/Library/LaunchAgents/local.rusty-spotlight.plist`), so it starts when you log in and restarts if it crashes;
- starts it. A magnifying glass appears in the menu bar.

Press **Option-Space** to open it. That is the shortcut until you choose another.

## First run

1. **Allow Input Monitoring.** macOS asks once whether Rusty Spotlight may receive keystrokes. Allow it in System Settings › Privacy & Security › Input Monitoring. The shortcut works without it, but other apps that watch the keyboard can then delay or swallow it. Rusty Spotlight only watches for its own shortcut and stores nothing you type.
2. **Choose the shortcut** in Settings › General: click the shortcut button and press the keys you want. It applies at once.
3. **To use Command-Space,** first turn off Spotlight's own shortcut: System Settings › Keyboard › Keyboard Shortcuts… › Spotlight › untick "Show Spotlight search". Then record Command-Space in Settings.
4. **Clipboard history** is off until you tick it in Settings › Plugins. It then has no shortcut until you record one on the same page; until then, type `clip`. Return copies the item; paste it afterwards with Command-V. For Shift-Command-Space, first untick "Ask Siri about active window" under Keyboard Shortcuts › Screenshots.
5. **File search** is off until you tick Files in Settings › Plugins. Names come from Spotlight. Desktop, Documents and Downloads stay hidden until Rusty Spotlight is allowed under System Settings › Privacy & Security › Files and Folders.

Open Settings from the menu bar icon, by typing `settings` in the launcher, or by opening the app again from Finder. From Settings you can also:

- change the glass colour and its strength;
- pick the default currency and the Ask tool;
- edit aliases and website keywords;
- hide the menu bar icon;
- turn start-at-login off.

## Plugins

Every feature is a plugin. Settings › Plugins lists them down the left; each has its own page with its switch and its settings (aliases under Apps, keywords under Websites, the default currency under Currency, and so on). The plugins: Apps, Ask, Websites, Calculator, Currency, Units and World time start on; Files, Clipboard, Homebrew and Scripts start off. A plugin that is off does no work at all. With Currency off, for example, no exchange rate is ever fetched or read from disk, and `100 usd` shows nothing.

The same switch in the configuration file:

```toml
[plugins.currency]
enabled = false
```

Clipboard history, while on:

- checks the clipboard about once a second and keeps text, images and copied files in `~/Library/Application Support/rusty-spotlight/clipboard`, readable only by you;
- never keeps a copy that a password manager marked as secret, nor anything copied while Passwords or Keychain Access is in front (`ignore_apps` in the configuration file changes that list);
- drops unpinned items after 30 days (`keep_days`), and keeps at most 250;
- does not record what was already on the clipboard when you switched it on.

Switching it off stops the checking at once. What was already saved stays on disk until you clear it with Command-K › Clear Unpinned, or delete that folder.

### System Settings

On by default. Every pane on your Mac, and every section a pane lists in its own search terms (about 650 on macOS 26), is searchable: `night` finds Displays › Night Shift options, `mic` finds the microphone permission in Privacy & Security, `hot corners` finds Desktop & Dock. Return opens System Settings at that place.

The list is read from the panes installed on this Mac (their `.searchTerms` files under `/System/Library/ExtensionKit/Extensions`), in your language, once at start on a background thread (about 20 ms). Nothing is fetched. `rusty-spotlight --settings night` prints how settings rank for a query.

### Homebrew

Off until you switch it on. Type `brew` for a quick-action dashboard or run commands directly: `brew ripgrep` searches every formula and cask (up to 50 scrollable matches, including locally installed tap packages), `brew install [--cask] <pkg|user/tap/pkg>`, `brew uninstall [--zap]`, `brew list`, `brew outdated`, `brew upgrade`, `brew update`, `brew reinstall`, `brew services`, `brew tap`/`untap`, `brew pin`/`unpin`, `brew leaves`, `brew info`, `brew deps`, `brew uses`, `brew cleanup`, `brew autoremove`, `brew doctor`, `brew config`, and `brew run <args>`. Return installs uninstalled packages and opens the management menu on installed ones; Command-K exposes every action including **Run in Terminal**.

- The catalogue (about 50 MB from formulae.brew.sh) is fetched once a week, only when you use a brew search, by a helper process that boils it down to a 1.6 MB index and exits. Local commands work immediately even offline.
- Read-only commands (`info`, `doctor`, `deps`, `uses`, `config`, dry runs) display output in an inline card; running jobs can be cancelled, and password-requiring installs offer one-press **Run in Terminal**.
- `rusty-spotlight --brew git` prints how packages rank for a query.

### Scripts

Off until you switch it on. An AppleScript saved under an alias runs when you type the alias: `quitall`, Return. Anything typed after the alias goes to the script as item 1 of `argv`, so `quitapp chrome` can hand "chrome" to a script that starts with `on run argv`. `script` lists the saved ones; Command-K on one offers Edit in Settings, Show in Finder and Delete (moving it to Trash). Each is listed by its alias with a line under it saying what it does: the script's opening comment (`-- Opens the mail digest`), which the assistant writes for you. A second comment gives it its own icon: `-- icon: Google Chrome` uses that app's icon, `-- icon: creditcard` an SF Symbol, and `-- icon: ~/Pictures/digest.png` a picture. A script can also show a card under its row when it leads the list: `-- card: https://example.com/summary.json` names an address, and the launcher fetches it (at most once a minute, without running the script) and draws what it returns. `-- card: disk.sh` names a card program instead, for figures no address serves: a file in `~/.config/rusty-spotlight/cards` that prints the same JSON. The launcher runs it by itself when the row is shown, at most once a minute, and stops it after 10 seconds, so it should only read and be quick. Ask the assistant for a card and it writes the program too, ready to inspect or edit on its own tab before you save. Click a card, or choose Keep Card Open from Command-K on its script, and it stays in a small window that floats over other apps and refreshes while visible (every 5 seconds for a local card program, every 30 seconds for a web address) until you close it or switch Scripts off. A script that is mostly its card can add `-- return: card`: Return then keeps the card open, and running the script moves to Command-K. The JSON may hold `title`, `note`, `text` and `updated` (strings), up to three `stats` (each `label`, `value`, `note`, and `tone` of `up` or `down`), and a `chart` with `prefix`, `points`, `labels`, a `band` of `low` and `high`, and `series` (each `name`, `values`, and `style` of `main`, `faint`, `dashed` or `dotted`). Typing the start of an alias lists it among the apps, and words from that line find it too.

Scripts are written in Settings › Plugins › Scripts, with the assistant you already use for Ask (its default tool). The page opens on the list of your scripts; click one to open it, or New Script. The editor is a Markdown conversation on the left and the script (plus a tab for its card program, if it has one) on the right. Type in the message box and press Return or the arrow in it (Shift-Return starts a new line; the box grows as you type; click the stop button to cancel while waiting):

- Say what the script should do, and it appears on the right.
- After that, each message changes it: a fix is made to the same script, and a different request replaces it. You can also edit the script or its card program by hand.
- Ask for a review ("review it") and the assistant answers in the conversation: what the script does step by step, which apps it controls, anything that deletes, sends or runs shell commands, and whether to change it first.

Give it an alias above the script (2–32 characters) and press **Save**: it is kept as `~/.config/rusty-spotlight/scripts/<alias>.applescript` and the page goes back to the list. A space in the alias becomes a hyphen. Saving an open script under another alias renames it (warning before overwriting another script); Delete moves it to Trash; All Scripts goes back (asking a second click if you have unsaved changes).

- Nothing an assistant writes is run as it arrives. A script runs only after you saved it, and only when you press Return on its alias.
- A script is compiled with `osacompile`, without being run, when it is written and again before it is saved; POSIX shell card programs are syntax-checked (`sh -n` / `zsh -f -n`) before saving too.
- The conversation says if the script or its card program runs shell commands, asks for your password, deletes things, or presses keys.
- The first time a script controls an app, macOS asks whether Rusty Spotlight may. Scripts that press keys or click also need Accessibility.
- If a script fails at runtime, the next time the panel opens it shows why (and Return opens `~/Library/Logs/rusty-spotlight/launcher.log`).

### A shortcut of its own

Clipboard history, file search and Homebrew search can each have their own shortcut, which opens the panel straight into that plugin: everything you type searches it, with no `clip` or `file` first. Record them on the plugin's page in Settings › Plugins, or set `hotkey` in the plugin's table:

```toml
[plugins.files]
enabled = true
hotkey = "opt+cmd+space"
```

Pressing the shortcut again closes the panel; pressing another plugin's shortcut switches to it. A shortcut is released while its plugin is off.

`rusty-spotlight --plugins` lists which are on; `--plugins "12*7"` also shows the row a query leads to.

## Ask (optional)

`?` questions go to an assistant CLI installed and signed in on your Mac, or to on-device **Apple Intelligence** (`FoundationModels`, Apple silicon running macOS 26 or later) when no CLI is installed. Nothing is set up by Rusty Spotlight itself, and it holds no API keys.

| Type | Tool | Expected at |
|---|---|---|
| `? question` | Default AI (Auto follows priority: Claude → Codex → Grok → Apple Intelligence) | Configured in Settings › Plugins › Ask |
| `?claude question` | [Claude Code](https://docs.anthropic.com/en/docs/claude-code) | `~/.local/bin/claude` |
| `?codex question` | [Codex CLI](https://github.com/openai/codex) | `codex` on your PATH |
| `?grok question` | Grok CLI | `grok` on your PATH |
| `?apple question` | Apple Intelligence (on-device) | macOS 26+ on Apple silicon |

In **Settings › Plugins › Ask**, open the 3-column picker to choose a provider, model, and thinking level (or Auto), and reorder fallback priority among installed providers. In **Settings › Plugins › Scripts**, click the model chip above the chat box to inherit Ask or pick a dedicated model for script writing. To add a custom CLI tool or change a path, edit `[ask.tools]` in the configuration file. Without any assistant, everything else still works.

## Configuration

Everything Settings changes is saved in `~/.config/rusty-spotlight/config.toml`. The file is created with comments on first run. Edits by hand apply the next time the panel opens.

| What | Where |
|---|---|
| Configuration | `~/.config/rusty-spotlight/config.toml` |
| What you pick, for ranking | `~/Library/Application Support/rusty-spotlight/usage.tsv` |
| Exchange rate cache | `~/Library/Application Support/rusty-spotlight/rates.tsv` |
| Log | `~/Library/Logs/rusty-spotlight/launcher.log` |

## Update a source install

```sh
git pull
./scripts/install.sh
```

The script rebuilds and replaces the installed copy. Your settings, learned ranking and the Input Monitoring permission are kept.

## Remove a source install

```sh
./scripts/uninstall.sh
```

This removes the app and its login item. It keeps your settings and usage data; delete `~/.config/rusty-spotlight` and `~/Library/Application Support/rusty-spotlight` to remove those too. Then remove Rusty Spotlight from System Settings › Privacy & Security › Input Monitoring, and turn Spotlight's shortcut back on if you turned it off.

## Troubleshooting

**The shortcut does nothing.**
- Check that the menu bar menu shows the shortcut next to "Open Rusty Spotlight". If another app owns that shortcut, the menu says it is unavailable; record a different one in Settings.
- For Command-Space, Spotlight's own shortcut must be off (see First run).
- The log records every press. If presses appear there but the panel doesn't, the log says why.

**It opens on the desktop instead of over a full-screen app.** The panel checks for this each time it opens and moves itself to the Space you're on. If it still happens, quit Rusty Spotlight from the menu bar and open it again, and send the log.

**"Rusty Spotlight" can't be opened because it is from an unidentified developer.** This shouldn't happen for a copy you built yourself. If it does, right-click the app in `/Applications`, choose Open, and confirm.

**The panel is too colourful, or not enough.** Settings › Appearance › Strength, or set Glass colour to None.

## Development

```sh
cargo test                       # core logic and the macOS shell's own tests
cargo run --release              # run from the build folder (no login item)
target/release/rusty-spotlight --rank saf   # show how a query ranks
target/release/rusty-spotlight --apps       # list the apps it found
swift scripts/make-icon.swift               # redraw assets/AppIcon.icns
swift scripts/record-demo.swift             # re-record assets/demo.mp4 (takes over the screen ~35 s)
./scripts/publish-site.sh                   # publish site/ and the demo to GitHub Pages
```

Quit an installed copy first, so the shortcut isn't taken twice. Run `./scripts/install.sh` again to put the installed copy back.

The code is in two crates:

- `crates/core` is the search engine: ranking, the calculator, currency parsing, units and time zones. It has no macOS code and is tested on its own.
- `crates/shell-macos` is the app: panel, hotkey, Settings and rate fetching, written with [objc2](https://github.com/madsmtm/objc2).

`docs/REQUIREMENTS.md` explains what it should do and why. `docs/PLAN.md` records what was built and checked.
