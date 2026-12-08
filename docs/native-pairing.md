# Native browser pairing on Linux

Load the AI Memory extension, then copy its 32-letter ID from the browser's extension manager. Use the Python environment where AI Memory is installed and keep that environment available. On Linux Brave:

```sh
ai-memory --db /path/to/archive.sqlite connect --browser brave --extension-id YOUR_EXTENSION_ID
```

For Google Chrome use `--browser chrome`. For Chromium use `--browser chromium`. For a custom user-data root, pass `--browser-user-data-dir /absolute/user-data-root` using the directory that contains the profiles. Open **AI Memory** from the toolbar. If the popup is already open, click **Settings → Check connection**. The popup connects automatically to the first archive registered for this extension ID in that browser root. The command reports `auto_connect: true` for that archive. Browser-managed native messaging authenticates the local connection and launches the host on demand.

An existing verified pairing stays pinned to its archive. If you register a second archive and the command reports `auto_connect: false`, use **Settings → Connect a different archive manually** with the `connection_file` printed by the command. If the file chooser closes the popup, use **Paste connection file contents instead** and click **Verify connection**. The optional version 2 file is under `<database filename>.files/native/<extension-id>/`.

If you move or reinstall the Python environment but keep the same archive and
extension pairing, run the registration command from the new environment with
`--repair-native`. Repair checks the existing manifest, archive, origin, and
generated launcher before refreshing its pinned executable paths. It does not reassign the
archive or replace another archive's discovery registration. Without this flag,
registration will not overwrite a different launcher. For a supported private WAL or clean rollback-journal
archive, repair checks the exact owned pairing descriptor against its
current archive through the installed Rust helper. It does not change the
descriptor, manifest, or allowed origin. A missing helper does not downgrade
an existing Rust launcher to Python. Supported packages also render the
same launchers, manifests, and pairing descriptor in Rust. The installer
checks the complete bytes and file ownership before changing any profile
files; a rejected artifact plan is not installed. For a new private browser
configuration with no `NativeMessagingHosts` directory, Rust publishes both
manifests together after installing the complete archive-side registry.
An existing profile or alias keeps the prior install rules and is never
replaced by this fresh-setup path.

On Linux with the packaged Rust native helper, a new ordinary registration
uses Rust to read the current binding for discovery and connection checks on
a private user-owned WAL or clean rollback-journal archive. Supported stable-ID ChatGPT, Claude and Dot
captures can use the local Rust writer when that archive has no publishing
binding or pending cloud state. A verified ChatGPT or single-account Claude capture can also use the
local writer when NotebookLM is configured but automatic publication is
explicitly off and no provider or publication state exists. That capture
does not wake a publisher. Other captures use the existing local writer
under the same account. Older installed launchers are not switched by
rerunning ordinary registration; `--repair-native` refreshes them without
changing the manifest, allowed origin, or paired archive. Use it again after
an executable update if the pinned helper has changed. Systems without the
supported helper keep the previous launcher.

The registration restricts each host to the specified extension origin. The discovery host reports the archive identity after checking the database in read-only mode. The archive host validates that identity, accepts atomic ingest packets, and returns counts. Per-user manifests are under `NativeMessagingHosts` in the browser's Linux configuration root. Existing different files are not overwritten. After moving or restoring a database, stop capture, inspect/remove only the previously registered AI Memory host manifest and discovery manifest pointing to that archive, then register the restored path and pair again. Do not remove any host manifest you cannot identify. Automatic registration currently supports Linux.

Existing browser selections and intervals survive the update. If an unpaired extension was registered before automatic connection was available, rerun the command with the updated local installation. This also upgrades legacy bearer pairing. `serve` and `connect --port` remain available for explicit legacy HTTP clients with separate per-database files. Specify the old token file explicitly for an existing trusted legacy client if necessary.

In **List mode**, the extension verifies page items against provider listing metadata. Checking or unchecking an item immediately updates local scope identifiers. A later browser capture sends transcripts through the native host. Existing archive records remain after you remove a saved scope.

Each browser profile keeps its own capture namespace. Checkpoints also include archive, provider, configured account label and saved selection. ChatGPT/Claude validate the current principal set before resuming. Gemini uses a hashed Google account identifier only when its bootstrap fields corroborate one. Otherwise it binds selections to a fingerprint of the current signed-in session. A changed fallback session is not proof of the original identity. If Gemini no longer recognizes the old selection, use List mode to reselect under the new session. A session without sufficient identity evidence cannot resume safely.

Discovery checkpoints retain only required listing metadata. Each worker slice fetches at most four new list pages and reads details for up to ten selected conversations. Previously acknowledged work is not a new import. If a worker stops during an individual Gemini detail, it rereads that one detail before releasing it to the archive. Partial turns are never committed out of order. A receipt or storage failure retains the old completed watermark. Byte-sized native packets are atomic; an oversized conversation with stable native message IDs may span multiple packets. Earlier acknowledged packets may survive a later failure and are idempotently replayed. A conversation that cannot fit safely is reported as skipped, never truncated or recorded as archived. Other selected conversations can still be saved.

ChatGPT and Claude captures are stored under the verified combination of user and workspace or organization. If an older record has the same conversation ID and only a workspace or organization, the archive preserves that record and saves the verified account's capture separately.

Protocol reference: [Chrome Native Messaging](https://developer.chrome.com/docs/extensions/develop/concepts/native-messaging).
