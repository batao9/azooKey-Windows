# Tauri + React + Typescript

This template should help get you started developing with Tauri, React and Typescript in Vite.

## Settings UI checks

```sh
npm run typecheck
npm test
npm run build
```

The browser regression check uses mocked Tauri commands and an existing Playwright installation (no new app dependency):

```sh
PLAYWRIGHT_MODULE=<absolute-path-to-playwright-module> node --test tests/settings-ui.browser.mjs
```

Optional environment variables: `PLAYWRIGHT_CHROMIUM_EXECUTABLE` for an existing Chromium binary, and `SETTINGS_UI_EVIDENCE_DIR` for screenshots. The check covers fixed editor actions at 800×600 and smaller sizes, validation, save failures, unsaved navigation/Back, mocked native-close events, modal focus, profile saving, external links, update badges, and dark mode. Native window close and Windows display scaling still require VM checks.

Windows backend checks: `cargo test -p frontend --lib`.

## Recommended IDE Setup

- [VS Code](https://code.visualstudio.com/) + [Tauri](https://marketplace.visualstudio.com/items?itemName=tauri-apps.tauri-vscode) + [rust-analyzer](https://marketplace.visualstudio.com/items?itemName=rust-lang.rust-analyzer)
