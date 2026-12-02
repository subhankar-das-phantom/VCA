# VCA Browser Bridge (Chrome MV3 Extension)

Local Chrome Manifest V3 bridge connecting the VCA Native Messaging host (`com.vca.bridge`) to `chrome.debugger` so voice automation can operate inside your normal Chrome profile without requiring remote-debugging flags (`--remote-debugging-port`).

## One-Time Unpacked Installation

Silent or forced extension installation is **not** attempted or supported. To load the extension manually in Chrome:

1. Open `chrome://extensions` in your Chrome browser.
2. Enable **Developer mode** using the toggle in the top-right corner.
3. Click **Load unpacked**.
4. Select this repository's `extension/` directory.
5. Verify the loaded extension shows ID `appenmknalkpliajihhbmolknikffipc` (derived deterministically from the RSA-2048 `"key"` in `manifest.json`), matching the Native Messaging host allowlist (`com.vca.bridge`).

## Permissions & Security Model

`manifest.json` requests only the minimum required permissions:

- `nativeMessaging`: communicates exclusively with the locally registered `com.vca.bridge` Native Messaging host.
- `tabs`: queries open tab IDs, titles, and URLs so VCA can target the intended web tab.
- `debugger`: attaches Chrome DevTools Protocol (`1.3`) to an explicitly targeted web tab.

Not requested: `<all_urls>`, unrestricted host permissions, `cookies`, `webRequest`, `scripting`, or `storage`.

### Chrome `debugger` Warning & Infobar

When installing or loading an extension with the `debugger` permission, Chrome warns that the extension can read and modify data on websites via debugging. Additionally, whenever VCA attaches `chrome.debugger` to a tab, Chrome displays a visible yellow infobar at the top of the window:

> *"VCA Browser Bridge" started debugging this browser*

This banner is a built-in Chrome security safeguard and cannot (and should not) be suppressed.

### Extension-Enforced Safeguards

Even when receiving requests from the local Native Messaging host, `background.js` independently enforces:

- **Closed command schema**: accepts only `ping`, `get_status`, `list_tabs`, `attach_tab`, `detach_tab`, `send_cdp_command`, and `cancel_request` on protocol `version: 1`.
- **Internal page blocking**: refuses `chrome://`, `chrome-extension://`, `devtools://`, `edge://`, `about:`, and `view-source:` URLs with `internal_page_blocked`, and automatically detaches if an attached tab navigates to an internal page.
- **Arbitrary JavaScript blocking**: blocks `Runtime.evaluate`, `Runtime.callFunctionOn`, `Runtime.compileScript`, `Runtime.runScript`, and `Page.addScriptToEvaluateOnNewDocument` with `arbitrary_js_blocked`.
- **Bounded execution & cleanup**: enforces per-request timeouts (`1..60000 ms`), cancellation (`cancel_request`), and automatic cleanup on `chrome.debugger.onDetach` and `chrome.tabs.onRemoved`.
- **Redacted diagnostics**: never logs CDP parameters, page contents, cookies, passwords, or form inputs to the service-worker console.

## Incognito Windows & Extension Updates

- **Updating the unpacked extension:** Whenever `extension/` is updated, open `chrome://extensions` and click the **Reload** icon on **VCA Browser Bridge**.
- **Launching Incognito URLs/searches:** `"open incognito"`, `"open incognito and go to ..."` and `"open incognito and search ..."` work via `--incognito` CLI flags even with Chrome's incognito extension toggle disabled.
- **Optional Incognito DOM control:** Chrome hides incognito tabs from MV3 extensions by default. If you want VCA to type, click, or read inside incognito tabs via the bridge, open **Details** for **VCA Browser Bridge** in `chrome://extensions` and turn ON **Allow in Incognito**. Otherwise VCA intentionally refuses incognito DOM actions rather than leaking into normal tabs (`tabs` metadata tags each tab with `incognito: boolean` and normal routing ignores incognito targets).
