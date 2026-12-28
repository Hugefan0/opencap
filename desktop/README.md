# OpenTag desktop

The desktop app for Linux (AppImage, deb) and Windows (MSI) ([ADR-0010](../docs/adr/0010-one-ui-web-and-tauri.md)). It runs an
OpenTag engine on this computer, keeps a list of engines on other computers, says how each of them is, and opens their web UI in
windows of their own. That web UI is the engine's (`<engine>/ui/`), so PLC writes follow the engine's own switches (off by default).

## How it is built

| Folder | What it is |
|---|---|
| `core/` (`opentag-desktop-core`) | everything the app knows and does: saved engines and their passwords, signing in to them, settings, the engine of this computer, the check of an engine, start at login, one app for each person. It has no window and is tested without a display |
| `src-tauri/` (`opentag-desktop`) | the windows, the tray and three commands. It draws the core's `State` and hands `Action`s on. `tests/thin_shell.rs` holds it to that |
| `launcher/` | the first window: a page that draws the state. Its colours are the web UI's (`engine/ui/tokens.css`) |
| `../engine/crates/opentag-shared` | what the engine and the app do the same way: files, locks, logs, HTTPS, an engine as a child ([ADR-0023](../docs/adr/0023-shared-crate-and-child-engine.md)) |

One way in, one way out: the page asks with `act` and `open`; after every change the core calls `changed`, and the shell sends the
new `State` to the page and the tray. Nobody keeps a copy that could be old.

**To add something:** put it into `core/` with a test, give it a field in `State` and an entry in `Action`, and draw it in
`launcher/`. What differs between the systems is in `core/src/platform/`, one file for each.

**What keeps it small and quick:**

- A window exists only while somebody looks at it. In the tray there is none, and no process of the browser that draws them.
- Nothing is asked in the background: the engines are checked while the launcher is visible, and the state is sent when it changes.
- Nothing waits on the main thread. Windows are made elsewhere (on Windows one made in an event handler never appears), and
  quitting closes them at once while the engine stops.
- `opentag-desktop --self-test report.json` starts all of it on folders of its own and writes how long the launcher, the engine
  and the web UI took. CI does that with every installer; it is also handy on a target PC.

## What it does

- **This computer:** the engine that comes with the app, with *Open*, *Start* and *Stop*. *Open* starts it if it has to. See
  [below](#the-engine-of-this-computer).
- **Other engines:** a name, an address, and the user name and password of an account there. The list is `profiles.json` in the
  settings folder of the app (Linux `~/.config/org.opentag.desktop/`, Windows `%APPDATA%\org.opentag.desktop\`). See
  [below](#signing-in-to-other-engines).
- **Passwords** are in the keychain of the system (Secret Service on Linux, Credential Manager on Windows) under
  `org.opentag.desktop`, never in a file.
- **How an engine is:** its version, how many of its devices answer, and who is signed in there or why nobody is. A shape and
  words say it, not only a colour.
- **What the web UI needs of a browser** (`src-tauri/src/windows.rs`): exported files go into the folder for downloads and the page
  says where; another window for the Quick Client; links to other places open in the browser, `https` only.
- **One app for each person:** a second start shows the first one. It is over at once even while the first is still loading, which
  takes GTK 25 s when the desktop has a portal service that does not come up.

**Preferences** are all off on a new installation, and in `settings.json` beside the list:

- *Start opentag when I log in*: `~/.config/autostart/` on Linux, `HKCU\…\CurrentVersion\Run` on Windows. It starts
  `opentag-desktop --minimized`, which has no window if there is a tray.
- *Keep running in the tray when the last window is closed*. Without it, closing the last window ends the app and its engine.
- *Start the engine of this computer with the app*, and *Open the engine I opened last with the app* (not at login).

The **tray icon** has a mark for how the engine is (a disc: it runs; a ring: it starts or stops; a triangle: look at it) and a menu
to show the launcher, open the last engine, start and stop the engine, and quit.

## The engine of this computer

- **Files:** Linux `~/.local/share/org.opentag.desktop/engine/`, Windows `%LOCALAPPDATA%\org.opentag.desktop\engine\`, with
  `config/`, `data/` and `logs/engine.log`. The first start makes them. An upgrade and removing the app leave them there.
- **Its address** is 127.0.0.1 and a free port, which it keeps as long as no other program takes it. It cannot be reached from
  another computer; for that, install the engine as a service.
- **There is no login.** The app gives the engine a secret when it starts it, and the windows are signed in with that as the admin
  `desktop` ([RFC 0005](../docs/rfc/0005-user-accounts.md), section 9). It is new each time the app starts and only in memory. An
  engine that is started again gets the same one, so its windows go on. Other people on this computer can read nothing there.
- **It runs as long as the app does**, also when the app is killed: it stops when its parent is gone. If it ends by itself it is
  started again after 1, 5 and then every 30 seconds. If its project does not load it is not; the launcher shows why and the end
  of the log.
- For a plant that has to be polled day and night, run the engine as a service instead
  ([Linux](../docs/install.md), [Windows](../docs/install-windows.md)), and add it to the list here.

## Signing in to other engines

The app signs in with the user name and the password of the entry and opens the window signed in (`core/src/sessions.rs`).

- **The password is optional.** Without one here, the engine asks for it when it is opened.
- **There is one session for each engine,** in memory only, for the check of the launcher and all windows. The app signs in again only
  when the engine says that the session has ended, as after its restart. It signs out when it ends; an engine that does not answer
  then holds it up for 0.3 s at most, with its windows closed already.
- **A password that was refused is not tried again** until something in the entry changes. Typing the same one again counts. An engine
  that asks to wait after too many wrong tries is left alone that long.
- **A window stays** as long as the address and the user of the entry are the same, with what was typed into it. When its session has
  ended the page asks for the password. *Open* in the launcher gives it the session that is valid by then, and it goes on. The app gives
  a window each session once, so that one that has ended does not come back when the page is loaded again, and it leaves a session
  alone that the person has made in the window (`core/src/page.js`).
- **An engine without accounts** opens as it is: on this computer it offers to make the first one. The launcher says so.
- **An engine that is older than the app** (release 1.0.1) knows only API tokens. It opens at its own login page, which asks for the
  token, and the launcher says that it is older. The app does not send it the password.
- **Entries from before the accounts** had a token and no user name. They sign in as `admin` with the token as the password: that is
  the account an engine makes of its token (`api.token_env`) when it is updated. For a token out of `api.tokens`, change the user name
  of the entry to the name the token had there. After release 1.0.1 the token has to be [typed once more](#coming-from-release-101).

## Security

- Only the launcher can ask the app for something, and only with the commands `state`, `act` and `open`. The capability
  (`src-tauri/capabilities/default.json`) lets it listen to events besides. There is no plugin for files, programs or HTTP.
- A window with the web UI of an engine is a page of that engine and has no command. It cannot leave the address of the engine.
  Its session is put into its `sessionStorage` only on that address. The page never gets the password.
- A password belongs to the address it was saved for. With another address it is deleted, and never sent there. It is sent only to
  what answers as an engine with accounts, and never after a redirect.
- An engine with `http://` on another computer is marked: passwords cross the network in the clear, also one that is typed in the
  window. That is for the plant's own network; where that is not enough, put an HTTPS proxy in front of the engine.
- The launcher has a strict Content-Security-Policy and writes text as text.
- `tauri` is locked to a reviewed version (`src-tauri/Cargo.toml` says what was looked at): that a page from elsewhere has no
  command depends on it. `--self-test` asks for a command in the window of the web UI and fails if it gets an answer.
- The app that is started later finds the first one through a port on 127.0.0.1 and a secret in a file that only this person
  can read. All it can ask for is to be shown.

## Develop

Rust 1.92+ (Tauri asks for it; the engine needs less). On Linux:

```bash
sudo apt-get install -y libwebkit2gtk-4.1-dev libssl-dev libayatana-appindicator3-dev librsvg2-dev libdbus-1-dev build-essential pkg-config file
```

```bash
cd desktop
cargo test -p opentag-desktop-core          # needs none of the packages above
cargo test                                  # all of it
export OPENTAG_DESKTOP_ENGINE_BIN=$PWD/../engine/target/debug/opentag-engine   # the engine of this computer
cargo run
OPENTAG_TEST_ENGINE_BIN=$OPENTAG_DESKTOP_ENGINE_BIN cargo test                 # the tests with the real engine too
NODE_PATH=<folder with playwright> node ../tests/ui/launcher.js x              # the launcher's page in a browser
NODE_PATH=<folder with playwright> node ../tests/ui/desktop_window.js <engine>   # the web UI as the app shows it
```

## Installers

[`desktop.yml`](../.github/workflows/desktop.yml) builds them with the engine inside, installs each one and runs the self-test.
The release workflow attaches them to each release ([docs/release.md](../docs/release.md)).

| Installer | Installs | Notes |
|---|---|---|
| `opentag-desktop_<v>_x64_en-US.msi` | `C:\Program Files\opentag-desktop\`, a Start menu entry | per machine; needs no internet where WebView2 is present, as on Windows 10 and 11. A PC without it needs Microsoft's offline installer first |
| `opentag-desktop_<v>_amd64.deb` | `/usr/bin/opentag-desktop`, `/usr/bin/opentag-desktop-engine`, a menu entry | can be installed beside the engine's own package; takes the place of `opencap-desktop` |
| `opentag-desktop_<v>_amd64.AppImage` | nothing: it runs where it is | the same two programs |

`<v>` is the version of the engine: a test compares `desktop/Cargo.toml` with `engine/Cargo.toml`.

**They are not signed.** That needs a certificate and is a decision of the owner. Windows SmartScreen therefore warns ("More info",
"Run anyway"). Check a download against `SHA256SUMS` of the release ([docs/release.md](../docs/release.md)).

To build them here:

```bash
(cd ../engine && cargo build --locked --release -p opentag-engine)
mkdir -p src-tauri/binaries
cp ../engine/target/release/opentag-engine "src-tauri/binaries/opentag-desktop-engine-$(rustc -vV | sed -n 's/host: //p')"
npx @tauri-apps/cli@2.13.1 build --config src-tauri/tauri.engine.conf.json
```

`tauri.engine.conf.json` is a file of its own so that `cargo build` works without an engine. The name of the product, the identifier
and the MSI's upgrade code stay as they are: with others, a new version is installed beside the old one and does not find its
engines and passwords (`src-tauri/tests/package.rs`). The upgrade code is the one of release 1.0.1.

## Coming from release 1.0.1

The app was called opencap desktop then. The MSI and the deb remove it; an AppImage you delete yourself. **Its files stay where they
are, and this app does not look at them:** it begins with an empty project and an empty list. To go on with yours, copy them:

1. **In the old app,** switch off *Start opencap when I log in* and quit it (*Quit opencap* in the tray menu). No `opencap-engine` may
   run any more.
2. **Install this version.** If you have started its engine already, quit the app and move its folder
   [`engine`](#the-engine-of-this-computer) out of the way: two projects cannot be mixed.
3. **Copy the files** while the app is closed. On Linux:

   ```bash
   mkdir -p ~/.config/org.opentag.desktop ~/.local/share/org.opentag.desktop
   cp ~/.config/org.opencap.desktop/*.json ~/.config/org.opentag.desktop/
   cp -a ~/.local/share/org.opencap.desktop/engine ~/.local/share/org.opentag.desktop/
   ```

   On Windows, in PowerShell:

   ```powershell
   $old, $new = 'org.opencap.desktop', 'org.opentag.desktop'
   New-Item -ItemType Directory -Force "$env:APPDATA\$new", "$env:LOCALAPPDATA\$new" | Out-Null
   Copy-Item "$env:APPDATA\$old\*.json" "$env:APPDATA\$new"
   Copy-Item -Recurse "$env:LOCALAPPDATA\$old\engine" "$env:LOCALAPPDATA\$new"
   ```

4. **Before you start the engine,** add two lines to the copied `engine/config/node.yaml`, if you use MQTT. 1.0.1 left them out of the
   file, and their defaults have changed. Write them below the `mqtt:` that is there. With a second `mqtt:` the engine would take only that
   one, without the address of your broker, and not say so:

   ```yaml
   mqtt:
     topic_prefix: opencap                  # otherwise the topics begin with opentag/
     password_env: OPENCAP_MQTT_PASSWORD    # otherwise the password is looked for in OPENTAG_MQTT_PASSWORD
   ```

   As long as a broker has a user name here and its password is not found, nothing is kept for it. For the OPC UA server and the data
   logger see [Upgrading from opencap](../docs/install.md#upgrading-from-opencap).
5. **In this app,** switch on *Start opentag when I log in*, and type the passwords of the other engines again (*Edit*). The old ones
   are in the keychain under `org.opencap.desktop`, where this app does not look; the list says "password in the keychain" all the
   same. The password of `admin` is the old API token, once that engine is
   [updated](../docs/releases.md#from-api-tokens-to-user-accounts).

| Copied | What comes of it |
|---|---|
| `engine/config/` | The project and the settings of the engine. The engine moves `project.json` and `node.yaml` into its database `opentag.db` when it starts, and keeps them as `*.imported`. No file needs another name, and a variable that is named in them keeps that name. `token_env: OPENCAP_API_TOKEN` has no use any more and can stay |
| `engine/data/` | Messages that wait for the broker are sent, under the topics they had. The alarms and the audit log go on |
| `profiles.json` | The list of the other engines, without their passwords |
| `settings.json` | The preferences. With this file the engine also keeps its port, the one in its settings |

**To delete when all is well:** the old folders; the old entries of the keychain (their names end in `.org.opencap.desktop` in the
Credential Manager of Windows); and on Windows the links `opencap-desktop` in the Start menu and on the desktop, which the MSI leaves
behind (they go too if you uninstall the old app before step 2). If you did not switch off the start at login,
`opencap-desktop.desktop` is still in `~/.config/autostart/`, or the value `opencap-desktop` under the `Run` key. It does nothing once
the old app is gone. An old AppImage that is still there does start: then two engines read the same PLCs, and because both have the
same name the broker throws them out in turns.

## Licences (ADR-0007)

Named by us: `tauri` and `tauri-build` 2 (with `tray-icon`), `keyring` 3, `dirs` 7, `url` 2, `serde`, `serde_json`, and through
`opentag-shared` `ureq` 3, `rustls`, `rustls-native-certs`, `fs4` and `getrandom`; all MIT, Apache-2.0 or ISC. The whole tree is
under the permissive licences of `deny.toml`, except **MPL-2.0** for five crates of Tauri's HTML handling (`cssparser`,
`cssparser-macros`, `selectors`, `dtoa-short`, `option-ext`), which we do not change. `r-efi` is used under MIT.
`cargo deny` checks that in CI (`licenses.yml`).

## Not there yet

Signed installers (a decision of the owner), updates from within the app, macOS, installing the engine as a service from the app.
