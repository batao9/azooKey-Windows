// Run: PLAYWRIGHT_MODULE=<installed playwright module> node --test tests/settings-ui.browser.mjs
// No production dependency is needed. Tauri commands are mocked for browser regression checks.
import test from "node:test";
import assert from "node:assert/strict";
import { mkdir, readFile } from "node:fs/promises";
import { fileURLToPath } from "node:url";
import path from "node:path";
import { createServer } from "vite";

const root = fileURLToPath(new URL("../", import.meta.url));
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright");

function installMock() {
    const config = {
        general: {}, shortcuts: {}, character_width: {}, learning: { mode: "enabled" }, debug: {},
        zenzai: { enable: true, profile: "old profile", backend: "vulkan", model: "v3.2-small" },
        romaji_table: { rows: [{ input: "ka", output: "か", next_input: "" }] },
        user_dictionary: { entries: Array.from({ length: 25 }, (_, i) => ({ reading: `よみ${i}`, word: `単語${i}` })) },
    };
    const effectiveModel = (backend, model) => (backend === "cuda" || backend === "vulkan" || model === "v3.2-small") ? "v3.2-small" : "v3.5-xsmall";
    window.settingsTest = { config, checks: 0, writes: 0, completedWrites: 0, updateStarts: 0, failStart: false, holdStart: false, failCheck: false, failSave: false, failLoad: sessionStorage.getItem("failSettingsLoad") === "true", available: true, holdSave: false, links: [], callbacks: {}, listeners: {}, nextCallback: 0, destroys: 0 };
    Object.assign(window.settingsTest, { restartBackends: [], restartModels: [], holdRestart: false, failRestart: false, backendRestartPending: false, restartMarkerReason: null });
    Object.assign(window.settingsTest, {
        defaultImeStatus: { state: "not_default", registered: true, enabled: true, is_default: false, detail: null },
        defaultImeStatusCalls: 0,
        failDefaultImeStatus: false,
        pendingDefaultImeStatusResolvers: [],
        holdDefaultImeStatus: false,
        setDefaultImeCalls: 0,
        holdSetDefaultIme: false,
        failSetDefaultIme: false,
        partialFailSetDefaultIme: false,
        openKeyboardSettingsCalls: 0,
        failOpenKeyboardSettings: false,
    });
    window.isTauri = true;
    window.__TAURI_INTERNALS__ = {
        metadata: { currentWindow: { label: "main" } },
        transformCallback: (callback) => {
            const id = ++window.settingsTest.nextCallback;
            window.settingsTest.callbacks[id] = callback;
            return id;
        },
        invoke: async (command, args) => {
            const state = window.settingsTest;
            switch (command) {
                case "plugin:app|version": return "0.1.0-batao.15";
                case "plugin:event|listen": state.listeners[args.handler] = args; return args.handler;
                case "plugin:event|unlisten": delete state.listeners[args.eventId]; return null;
                case "plugin:window|destroy": state.destroys++; return null;
                case "take_config_startup_notice":
                case "take_update_install_result": return null;
                case "get_initial_route": return sessionStorage.getItem("mockInitialRoute") || null;
                case "get_config":
                    if (state.failLoad) throw new Error("mock load failure");
                    return structuredClone(config);
                case "gpu_model_status":
                    return [!state.missingModel, !!state.userModel, "zenz-v3.2-small.gguf"];
                case "download_gpu_model":
                    if (!args.id) throw "missing download id";
                    state.downloadId = args.id;
                    if (state.activeDownload) throw "busy";
                    if (state.offline) throw "download";
                    if (state.holdDownload) {
                        state.activeDownload = true;
                        state.callbacks[args.progress.id]({ id: 0, message: 42 });
                        return new Promise((_, reject) => {
                            state.cancel = () => {
                                state.activeDownload = false;
                                reject("cancelled");
                            };
                        });
                    }
                    state.missingModel = false;
                    state.userModel = true;
                    if (effectiveModel(config.zenzai.backend, config.zenzai.model) === "v3.2-small" && state.restartMarkerReason !== "config") {
                        state.backendRestartPending = true;
                        state.restartMarkerReason = "download";
                    }
                    return;
                case "cancel_gpu_model":
                    if (args.id !== state.downloadId) return;
                    state.downloadCancels = (state.downloadCancels || 0) + 1;
                    state.cancel?.();
                    return;
                case "delete_gpu_model":
                    if (state.activeDownload) throw "busy";
                    if (state.failDelete) throw "in use";
                    state.missingModel = true;
                    state.userModel = false;
                    if (state.restartMarkerReason === "download") {
                        state.backendRestartPending = false;
                        state.restartMarkerReason = null;
                    }
                    return;
                case "get_zenzai_settings":
                    if (state.failLoad) throw new Error("mock load failure");
                    return { zenzai: structuredClone(config.zenzai), backend_restart_pending: state.backendRestartPending };
                case "update_config":
                    state.writes++;
                    try {
                        while (state.holdSave) await new Promise((resolve) => setTimeout(resolve, 20));
                        if (state.failSave) throw new Error("mock save failure");
                        if (effectiveModel(config.zenzai.backend, config.zenzai.model) === "v3.2-small" && config.zenzai.enable !== args.newConfig.zenzai.enable) {
                            state.backendRestartPending = true;
                            state.restartMarkerReason = "config";
                        }
                        Object.assign(config, structuredClone(args.newConfig));
                        return { saved: true, server_applied: true, changed: true, config: structuredClone(config) };
                    } finally {
                        state.completedWrites++;
                    }
                case "check_for_updates":
                    state.checks++;
                    if (state.failCheck) throw new Error("mock update failure");
                    return { current_version: "0.1.0-batao.15", latest_version: "0.1.0-batao.16", release_url: "https://github.com/batao9/azooKey-Windows/releases/tag/v0.1.0-batao.16", update_available: state.available };
                case "start_update":
                    state.updateStarts++;
                    while (state.holdStart) await new Promise((resolve) => setTimeout(resolve, 20));
                    if (state.failStart) throw new Error("mock updater launch failure");
                    return { launched: true };
                case "check_capability": return { cpu: true, cuda: false, vulkan: true };
                case "get_default_romaji_rows": return [{ input: "ka", output: "か", next_input: "" }, { input: "kk", output: "っ", next_input: "k" }];
                case "plugin:opener|open_url": state.links.push(args.url); return null;
                case "restart_server":
                    state.restartBackends.push(args.zenzaiBackend);
                    state.restartModels.push(args.zenzaiModel);
                    if (args.zenzaiBackend || args.zenzaiModel) {
                        const nextBackend = args.zenzaiBackend ?? config.zenzai.backend;
                        const nextModel = effectiveModel(nextBackend, args.zenzaiModel ?? config.zenzai.model);
                        if (config.zenzai.backend !== nextBackend || config.zenzai.model !== nextModel) {
                            config.zenzai.backend = nextBackend;
                            config.zenzai.model = nextModel;
                            state.backendRestartPending = true;
                            state.restartMarkerReason = "config";
                        }
                    }
                    while (state.holdRestart) await new Promise((resolve) => setTimeout(resolve, 20));
                    if (state.failRestart) throw new Error("mock restart failure");
                    state.backendRestartPending = false;
                    state.restartMarkerReason = null;
                    return true;
                case "reset_learning_history": return { reset: true, server_applied: true };
                case "get_default_ime_status": {
                    state.defaultImeStatusCalls++;
                    if (state.holdDefaultImeStatus) {
                        return new Promise((resolve, reject) => {
                            state.pendingDefaultImeStatusResolvers.push({ resolve, reject });
                        });
                    }
                    if (state.failDefaultImeStatus) throw new Error("mock default ime status failure");
                    return structuredClone(state.defaultImeStatus);
                }
                case "set_default_ime": {
                    state.setDefaultImeCalls++;
                    while (state.holdSetDefaultIme) await new Promise((resolve) => setTimeout(resolve, 20));
                    if (state.failSetDefaultImeAfterMutation) {
                        state.defaultImeStatus = { state: "default", registered: true, enabled: true, is_default: true, detail: null };
                        throw new Error("mock readback failure after mutation");
                    }
                    if (state.failSetDefaultIme) throw new Error("mock set default ime failure");
                    if (state.partialFailSetDefaultIme) {
                        state.defaultImeStatus = { state: "not_default", registered: true, enabled: true, is_default: false, detail: null };
                        return {
                            applied: false,
                            enabled_now: true,
                            status: structuredClone(state.defaultImeStatus),
                            message: "azooKey を有効にしましたが、既定の IME への変更を確認できませんでした。",
                        };
                    }
                    state.defaultImeStatus = { state: "default", registered: true, enabled: true, is_default: true, detail: null };
                    return {
                        applied: true,
                        enabled_now: false,
                        status: structuredClone(state.defaultImeStatus),
                        message: null,
                    };
                }
                case "open_windows_keyboard_settings": {
                    state.openKeyboardSettingsCalls++;
                    if (state.failOpenKeyboardSettings) throw new Error("mock open settings failure");
                    return null;
                }
                default: throw new Error(`Unmocked command: ${command}`);
            }
        },
    };
}

async function assertInViewport(locator, page) {
    const rect = await locator.boundingBox();
    const { width, height } = page.viewportSize();
    assert.ok(rect && rect.x >= 0 && rect.y >= 0 && rect.x + rect.width <= width + 1 && rect.y + rect.height <= height + 1, "control must remain inside the viewport");
}

test("settings layout, editing safety, navigation and update badge", async () => {
    const server = await createServer({ root, configFile: path.join(root, "vite.config.ts"), server: { host: "127.0.0.1", port: 0 }, logLevel: "error" });
    await server.listen();
    const address = server.httpServer.address();
    const base = `http://127.0.0.1:${address.port}`;
    const browser = await chromium.launch({ headless: true, executablePath: process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE }).catch(async (error) => {
        await server.close();
        throw error;
    });
    const context = await browser.newContext({ viewport: { width: 800, height: 600 } });
    await context.addInitScript(installMock);
    const page = await context.newPage();
    const runtimeErrors = [];
    page.on("pageerror", (error) => runtimeErrors.push(error.message));
    const evidence = process.env.SETTINGS_UI_EVIDENCE_DIR;
    const screenshot = async (name) => {
        if (!evidence) return;
        await mkdir(evidence, { recursive: true });
        await page.screenshot({ path: path.join(evidence, `${name}.png`) });
    };
    const emitClose = () => page.evaluate(async () => {
        const state = window.settingsTest;
        const listeners = Object.values(state.listeners).filter((listener) => listener.event === "tauri://close-requested");
        if (listeners.length !== 1) throw new Error("native close listener must not leak across navigation or StrictMode");
        await Promise.all(listeners.map((listener) => state.callbacks[listener.handler]({ event: listener.event, id: listener.handler, payload: {} })));
    });
    try {
        await page.goto(`${base}/dictionary`);
        await page.getByRole("textbox", { name: "1 行目の読み", exact: true }).waitFor();
        await page.getByLabel("更新があります", { exact: true }).waitFor();
        assert.equal(await page.evaluate(() => window.settingsTest.checks), 1, "startup check runs once, even in StrictMode");

        const sidebarNavNames = ["全般", "入力と文字", "変換と学習", "キーとローマ字", "ユーザ辞書", "詳細設定", /azooKeyについて/];
        const toggleButton = page.getByRole("button", { name: "設定メニューを開閉", exact: true });
        const measureSidebarIcons = async () => {
            const toggleSvg = await toggleButton.locator("svg").boundingBox();
            const navSvgs = [];
            for (const name of sidebarNavNames) {
                const link = page.getByRole("link", { name, exact: typeof name === "string" });
                navSvgs.push(await link.locator("svg").boundingBox());
            }
            return { toggleSvg, navSvgs };
        };
        const expandedMetrics = await measureSidebarIcons();
        assert.ok(expandedMetrics.toggleSvg, "sidebar toggle icon is visible when expanded");
        for (const iconBox of expandedMetrics.navSvgs) {
            assert.ok(iconBox, "nav icon is visible when expanded");
            assert.ok(
                Math.abs(iconBox.x - expandedMetrics.toggleSvg.x) <= 1,
                `expanded toggle icon (x=${expandedMetrics.toggleSvg.x}) must align with nav icon (x=${iconBox.x})`
            );
        }
        assert.ok(expandedMetrics.toggleSvg.y < expandedMetrics.navSvgs[0].y, "toggle icon sits above nav icons");

        await toggleButton.click();
        const rail = page.locator('[data-slot="sidebar"][data-state="collapsed"]');
        await rail.waitFor();
        await page.waitForFunction(() => {
            const el = document.querySelector('[data-slot="sidebar-container"]');
            return el && el.getBoundingClientRect().width <= 52;
        });
        const collapsedMetrics = await measureSidebarIcons();
        assert.ok(
            Math.abs(collapsedMetrics.toggleSvg.x - expandedMetrics.toggleSvg.x) <= 1
            && Math.abs(collapsedMetrics.toggleSvg.y - expandedMetrics.toggleSvg.y) <= 1,
            "sidebar toggle icon must not shift when collapsing"
        );
        for (let i = 0; i < sidebarNavNames.length; i++) {
            const name = sidebarNavNames[i];
            const link = page.getByRole("link", { name, exact: typeof name === "string" });
            await assertInViewport(link, page);
            assert.ok(await link.locator("svg").isVisible(), "collapsed sidebar retains each navigation icon");
            assert.ok(await link.locator("span").first().isHidden(), "collapsed sidebar hides labels, not links");
            assert.ok(
                Math.abs(collapsedMetrics.navSvgs[i].x - expandedMetrics.navSvgs[i].x) <= 1
                && Math.abs(collapsedMetrics.navSvgs[i].y - expandedMetrics.navSvgs[i].y) <= 1,
                `sidebar item ${String(name)} shifted on collapse: expanded=(${expandedMetrics.navSvgs[i].x},${expandedMetrics.navSvgs[i].y}) collapsed=(${collapsedMetrics.navSvgs[i].x},${collapsedMetrics.navSvgs[i].y})`
            );
            assert.ok(
                Math.abs(collapsedMetrics.navSvgs[i].x - collapsedMetrics.toggleSvg.x) <= 1,
                `collapsed toggle icon must align with nav icon ${String(name)}`
            );
        }
        const badge = page.getByLabel("更新があります", { exact: true });
        await assertInViewport(badge, page);
        assert.equal((await badge.boundingBox()).width, 8, "collapsed About keeps a red update dot");
        await page.getByRole("link", { name: "全般", exact: true }).hover();
        await page.getByRole("tooltip", { name: "全般", exact: true }).waitFor();
        await page.getByRole("link", { name: "全般", exact: true }).click();
        await page.getByRole("heading", { name: "Zenzai", exact: true }).waitFor();
        assert.equal(await page.locator(".settings-content > section").first().getByRole("heading").innerText(), "Zenzai");
        assert.ok((await page.locator('[data-slot="sidebar-container"]').boundingBox()).width <= 64, "collapsed sidebar is a narrow icon rail");
        await screenshot("sidebar-icons");
        await page.getByRole("link", { name: "入力と文字", exact: true }).click();
        for (const label of ["数字", "() {} []", "、。", "･ ｢｣", "\" '", ": ;", "# % & @ $ ^ _ | ` \\", "~", "< > = + - / *", "? !"]) {
            await page.getByLabel(label, { exact: true }).waitFor();
        }
        await page.getByRole("button", { name: "設定メニューを開閉", exact: true }).click();
        await page.locator('[data-slot="sidebar"][data-state="expanded"]').waitFor();
        await page.getByRole("link", { name: "ユーザ辞書", exact: true }).click();
        await page.getByRole("button", { name: "行を追加", exact: true }).click();
        const reading = page.getByRole("textbox", { name: "26 行目の読み", exact: true });
        await reading.fill("ついか");
        await page.getByRole("button", { name: "保存", exact: true }).click();
        await page.getByText("単語を入力してください", { exact: true }).waitFor();
        const word = page.getByRole("textbox", { name: "26 行目の単語", exact: true });
        assert.ok(await word.evaluate((element) => element === document.activeElement));
        await word.fill("追加");
        const scrollBefore = await reading.evaluate((element) => element.closest("table").parentElement.scrollTop);
        assert.ok(scrollBefore > 0);
        await assertInViewport(page.getByRole("button", { name: "保存", exact: true }), page);
        await assertInViewport(page.getByRole("button", { name: "行を追加", exact: true }), page);
        await screenshot("dictionary-bottom");

        await page.evaluate(() => { window.settingsTest.holdSave = true; });
        await page.getByRole("button", { name: "保存", exact: true }).click();
        await page.getByText("保存中", { exact: true }).waitFor();
        assert.ok(await reading.isDisabled());
        assert.ok(await page.getByRole("button", { name: "行を追加", exact: true }).isDisabled());
        await page.evaluate(() => { window.settingsTest.holdSave = false; });
        await page.getByText("ユーザ辞書を保存しました", { exact: true }).waitFor();
        assert.equal(await page.evaluate(() => window.settingsTest.writes), 1);
        assert.equal(await reading.evaluate((element) => element.closest("table").parentElement.scrollTop), scrollBefore);

        await page.getByRole("link", { name: "入力と文字", exact: true }).click();
        await page.getByRole("link", { name: "ユーザ辞書", exact: true }).click();
        await word.fill("変更");
        await page.evaluate(() => { window.settingsTest.failSave = true; });
        await page.getByRole("button", { name: "保存", exact: true }).click();
        await page.getByText("ユーザ辞書の保存に失敗しました", { exact: true }).waitFor();
        await page.getByText("未保存の変更", { exact: true }).waitFor();
        assert.equal(await word.inputValue(), "変更");
        await page.evaluate(() => history.back());
        await page.getByRole("alertdialog").waitFor();
        await page.getByRole("button", { name: "編集を続ける", exact: true }).click();
        assert.ok(page.url().endsWith("/dictionary"), "Back must not silently discard a draft");
        await page.getByRole("link", { name: "キーとローマ字", exact: true }).click();
        await page.getByRole("alertdialog").waitFor();
        await page.getByRole("button", { name: "編集を続ける", exact: true }).click();
        assert.ok(page.url().endsWith("/dictionary"));
        await page.getByRole("link", { name: "キーとローマ字", exact: true }).click();
        await page.getByRole("button", { name: "破棄して移動", exact: true }).click();
        await page.evaluate(() => { window.settingsTest.failSave = false; });

        await page.getByRole("button", { name: "編集", exact: true }).click();
        await page.getByRole("dialog").waitFor();
        await page.getByRole("button", { name: "行を追加", exact: true }).click();
        await page.getByRole("textbox", { name: "2行目 入力", exact: true }).fill("ki");
        await page.getByRole("button", { name: "保存", exact: true }).click();
        await page.getByText("出力を記入してください", { exact: true }).waitFor();
        const output = page.getByRole("textbox", { name: "2行目 出力", exact: true });
        assert.ok(await output.evaluate((element) => element === document.activeElement));
        await output.fill("き");
        await emitClose();
        await page.getByRole("alertdialog").waitFor();
        assert.equal(await page.evaluate(() => window.settingsTest.destroys), 0, "dirty Romaji must prevent native close");
        await page.keyboard.press("Tab");
        assert.ok(await page.evaluate(() => !!document.activeElement.closest('[role="alertdialog"]')));
        await page.getByRole("button", { name: "編集を続ける", exact: true }).click();
        await page.locator('[role="alertdialog"]').waitFor({ state: "detached" });
        assert.equal(await output.inputValue(), "き");
        await emitClose();
        await page.getByRole("alertdialog").waitFor();
        await page.keyboard.press("Escape");
        // Wait for the closing focus scope/exit animation before testing the underlying modal.
        await page.locator('[role="alertdialog"]').waitFor({ state: "detached" });
        assert.equal(await output.inputValue(), "き");
        // Radix removes the closed focus scope in a deferred cleanup after DOM detachment.
        await page.evaluate(() => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve))));
        await page.getByRole("button", { name: "保存", exact: true }).focus();
        await page.keyboard.press("Tab");
        assert.ok(await page.evaluate(() => !!document.activeElement.closest('[role="dialog"]')), "Tab must stay inside the modal");
        await page.keyboard.press("Escape");
        await page.getByRole("alertdialog").waitFor();
        await page.getByRole("button", { name: "編集を続ける", exact: true }).click();
        await page.getByRole("button", { name: "初期値に戻す", exact: true }).click();
        await emitClose();
        await page.getByRole("alertdialog").getByRole("button", { name: "破棄して閉じる", exact: true }).waitFor();
        await page.getByRole("alertdialog").getByRole("button", { name: "編集を続ける", exact: true }).click();
        await page.getByRole("alertdialog").getByText("初期値に戻しますか？", { exact: true }).waitFor();
        await page.getByRole("alertdialog").getByRole("button", { name: "初期値に戻す", exact: true }).click();
        await page.getByRole("textbox", { name: "2行目 入力", exact: true }).waitFor();
        assert.equal(await page.getByRole("textbox", { name: "2行目 入力", exact: true }).inputValue(), "kk");
        await screenshot("romaji-editor");
        await page.getByRole("button", { name: "保存", exact: true }).click();
        await page.getByRole("dialog").waitFor({ state: "hidden" });

        const generalLink = page.getByRole("link", { name: "全般", exact: true });
        const input = page.getByRole("link", { name: "入力と文字", exact: true });
        await generalLink.click();
        const backend = page.getByRole("combobox", { name: "バックエンド", exact: true });
        const modelV35 = page.getByRole("radio", { name: "Zenz v3.5-xsmall", exact: true });
        const modelV32 = page.getByRole("radio", { name: "Zenz v3.2-small", exact: true });
        const applyBackend = page.getByRole("button", { name: "保存して適用", exact: true });
        const chooseBackend = async (name) => {
            await backend.click();
            await page.getByRole("option", { name, exact: true }).click();
        };
        await applyBackend.waitFor();
        // GPU disables v3.5-xsmall and selects v3.2-small without showing the CPU recommendation.
        assert.equal(await modelV35.getAttribute("aria-disabled"), "true");
        assert.equal(await modelV32.getAttribute("aria-checked"), "true");
        assert.equal(await page.getByText(/Zenz v3.5-xsmall がおすすめです/).count(), 0);
        assert.ok(await applyBackend.isDisabled(), "already-saved backend must not restart the server");
        await applyBackend.evaluate((button) => button.click());
        await chooseBackend("CPU");
        assert.equal(await modelV35.getAttribute("aria-checked"), "true");
        await chooseBackend("Vulkan");
        assert.equal(await modelV32.getAttribute("aria-checked"), "true");
        assert.ok(await applyBackend.isDisabled(), "reverting to the saved backend must clear the draft");
        await input.click();
        await page.getByLabel("句読点", { exact: true }).waitFor();
        await generalLink.click();
        await chooseBackend("CPU");
        assert.equal(await page.evaluate(() => window.settingsTest.config.zenzai.backend), "vulkan", "selecting must not save or affect the running server");
        assert.deepEqual(await page.evaluate(() => window.settingsTest.restartBackends), []);
        await emitClose();
        await page.getByRole("button", { name: "破棄して閉じる", exact: true }).waitFor();
        assert.equal(await page.evaluate(() => window.settingsTest.destroys), 0);
        await page.getByRole("button", { name: "編集を続ける", exact: true }).click();
        await page.getByRole("alertdialog").waitFor({ state: "hidden" });
        await page.evaluate(() => history.back());
        await page.getByRole("button", { name: "破棄して移動", exact: true }).waitFor();
        await page.getByRole("button", { name: "編集を続ける", exact: true }).click();
        await page.getByRole("alertdialog").waitFor({ state: "hidden" });
        assert.match(await backend.innerText(), /CPU/);
        await input.click();
        await page.getByRole("button", { name: "破棄して移動", exact: true }).click();
        await page.getByLabel("句読点", { exact: true }).waitFor();
        await generalLink.click();
        await backend.getByText("Vulkan", { exact: true }).waitFor();
        assert.ok(await applyBackend.isDisabled());
        await chooseBackend("CPU");
        await page.evaluate(() => { window.settingsTest.holdRestart = true; window.settingsTest.failRestart = true; });
        await applyBackend.click();
        const restarting = page.getByRole("button", { name: "再起動中…", exact: true });
        await restarting.waitFor();
        assert.ok(await restarting.isDisabled());
        assert.ok(await backend.isDisabled());
        await restarting.evaluate((button) => button.click());
        await page.evaluate(() => { window.settingsTest.holdRestart = false; });
        const savedButPending = page.getByText("変換サーバーの再起動待ちです。「適用を再試行」を押してください。", { exact: true });
        await savedButPending.waitFor();
        await input.click();
        await page.getByLabel("句読点", { exact: true }).waitFor();
        await generalLink.click();
        await savedButPending.waitFor();
        const retryBackend = page.getByRole("button", { name: "適用を再試行", exact: true });
        assert.ok(await retryBackend.isEnabled(), "a saved, not-yet-applied backend can be retried after navigation");
        await page.evaluate(() => { window.settingsTest.failRestart = false; });
        await retryBackend.click();
        await page.getByText("設定を保存し、変換サーバーを再起動しました。", { exact: true }).waitFor();
        assert.ok(await applyBackend.isDisabled());
        await applyBackend.evaluate((button) => button.click());
        assert.deepEqual(await page.evaluate(() => window.settingsTest.restartBackends), ["cpu", "cpu"]);
        assert.equal(await page.evaluate(() => window.settingsTest.config.zenzai.backend), "cpu");
        assert.equal(await page.evaluate(() => window.settingsTest.config.zenzai.model), "v3.5-xsmall");

        // CPU + v3.2-small shows embedded recommendation footer and can switch back to v3.5.
        await modelV32.click();
        await page.getByText("CPU では高速・軽量な Zenz v3.5-xsmall がおすすめです", { exact: true }).waitFor();
        await page.getByRole("button", { name: "v3.5 を選ぶ", exact: true }).click();
        assert.equal(await modelV35.getAttribute("aria-checked"), "true");
        assert.equal(await page.getByText(/Zenz v3.5-xsmall がおすすめです/).count(), 0);

        // Apply CPU + v3.2-small, then verify disable restart, retry when failed, and delete while disabled.
        await page.evaluate(() => Object.assign(window.settingsTest, { missingModel: false, userModel: true }));
        await input.click();
        await page.getByLabel("句読点", { exact: true }).waitFor();
        await generalLink.click();
        await modelV32.click();
        await applyBackend.click();
        await page.getByText("設定を保存し、変換サーバーを再起動しました。", { exact: true }).waitFor();
        assert.equal(await page.evaluate(() => window.settingsTest.config.zenzai.backend), "cpu");
        assert.equal(await page.evaluate(() => window.settingsTest.config.zenzai.model), "v3.2-small");

        // Unsaved draft model switch to v3.5 must not stop enable toggle from restarting the saved CPU+v3.2 server.
        await modelV35.click();
        const cpuRestarts = await page.evaluate(() => window.settingsTest.restartBackends.length);
        await page.evaluate(() => { window.settingsTest.failRestart = true; });
        await page.locator("#zenzai-enable").click();
        await page.waitForFunction((n) => window.settingsTest.restartBackends.length === n + 1, cpuRestarts);
        assert.equal(await page.evaluate(() => window.settingsTest.config.zenzai.enable), false);
        assert.equal(await page.evaluate(() => window.settingsTest.config.zenzai.model), "v3.2-small", "enable toggle must not save draft model");
        await savedButPending.waitFor();
        const disabledDelete = page.getByRole("button", { name: "削除", exact: true });
        assert.ok(await disabledDelete.isDisabled(), "delete must stay disabled until the disable restart finishes");
        await page.evaluate(() => { window.settingsTest.failRestart = false; });
        await retryBackend.click();
        await page.waitForFunction((n) => window.settingsTest.restartBackends.length === n + 2, cpuRestarts);
        assert.ok(await disabledDelete.isEnabled(), "delete becomes available after disable restart succeeds");
        await disabledDelete.click();
        await page.waitForFunction(() => window.settingsTest.userModel === false);
        await page.locator("#zenzai-enable").click();
        await page.waitForFunction(() => window.settingsTest.config.zenzai.enable === true);
        // Restore CPU + v3.5-xsmall before GPU download tests.
        await modelV35.click();
        await applyBackend.click();
        await page.getByText("設定を保存し、変換サーバーを再起動しました。", { exact: true }).waitFor();

        await page.evaluate(() => Object.assign(window.settingsTest, { missingModel: true, holdDownload: true }));
        await input.click();
        await page.getByLabel("句読点", { exact: true }).waitFor();
        await generalLink.click();
        await chooseBackend("Vulkan");
        const modelDownload = page.getByRole("button", { name: "ダウンロード (70.45 MiB)", exact: true });
        await modelDownload.click();
        await page.locator('progress[value="42"]').waitFor();
        assert.ok(await page.locator("#zenzai-enable").isDisabled());
        assert.ok(await applyBackend.isDisabled());
        await page.getByRole("button", { name: "中止", exact: true }).click();
        await page.getByText("ダウンロードを中止しました。").waitFor();
        await page.evaluate(() => Object.assign(window.settingsTest, { holdDownload: false, offline: true }));
        await modelDownload.click();
        await page.getByText(/モデルを変更できませんでした/).waitFor();
        assert.equal(await page.evaluate(() => window.settingsTest.config.zenzai.backend), "cpu");
        await page.evaluate(() => { window.settingsTest.offline = false; });
        await modelDownload.click();
        await page.getByText("取得済", { exact: true }).waitFor();
        assert.ok(await applyBackend.isEnabled());
        await page.evaluate(() => { window.settingsTest.failDelete = true; });
        await page.getByRole("button", { name: "削除", exact: true }).click();
        await page.getByText(/モデルを削除できませんでした。使用中の場合は先に Zenz v3\.5-xsmall/).waitFor();
        await page.evaluate(() => { window.settingsTest.failDelete = false; });
        await page.getByRole("button", { name: "削除", exact: true }).click();
        await modelDownload.waitFor();
        assert.ok(await applyBackend.isDisabled());
        await page.evaluate(() => Object.assign(window.settingsTest, { holdDownload: true }));
        await modelDownload.click();
        await page.locator('progress[value="42"]').waitFor();
        await input.click();
        await page.getByRole("button", { name: "破棄して移動", exact: true }).click();
        await page.getByLabel("句読点", { exact: true }).waitFor();
        assert.equal(await page.evaluate(() => window.settingsTest.activeDownload), false, "leaving during download must cancel it");
        await generalLink.click();
        await page.evaluate(() => Object.assign(window.settingsTest, { holdDownload: false }));
        await chooseBackend("Vulkan");
        await modelDownload.click();
        await page.getByText("取得済", { exact: true }).waitFor();
        await applyBackend.click();
        await page.getByText("設定を保存し、変換サーバーを再起動しました。", { exact: true }).waitFor();
        await page.evaluate(() => Object.assign(window.settingsTest, { missingModel: true, userModel: false, backendRestartPending: false, restartMarkerReason: null }));
        await input.click();
        await page.getByLabel("句読点", { exact: true }).waitFor();
        await generalLink.click();
        await modelDownload.click();
        await page.getByText("取得済", { exact: true }).waitFor();
        await page.getByRole("button", { name: "削除", exact: true }).click();
        await modelDownload.waitFor();
        await input.click();
        await page.getByLabel("句読点", { exact: true }).waitFor();
        await generalLink.click();
        await modelDownload.waitFor();
        assert.equal(await savedButPending.count(), 0, "deleting model must not leave a stuck pending restart alert");
        await modelDownload.click();
        await page.getByText("取得済", { exact: true }).waitFor();
        await applyBackend.click();
        await page.getByText("設定を保存し、変換サーバーを再起動しました。", { exact: true }).waitFor();
        await input.click();
        await page.getByLabel("句読点", { exact: true }).waitFor();
        await generalLink.click();
        await page.getByText("取得済", { exact: true }).waitFor();
        assert.equal(await savedButPending.count(), 0, "applying the downloaded model clears the pending restart");
        const restarts = await page.evaluate(() => window.settingsTest.restartBackends.length);
        await page.locator("#zenzai-enable").click();
        await page.waitForFunction(() => !window.settingsTest.config.zenzai.enable);
        await page.waitForFunction(n => window.settingsTest.restartBackends.length === n + 1, restarts);
        await page.evaluate(() => { window.settingsTest.failRestart = true; });
        await page.locator("#zenzai-enable").click();
        await page.waitForFunction(n => window.settingsTest.restartBackends.length === n + 2, restarts);
        await savedButPending.waitFor();
        await input.click();
        await page.getByLabel("句読点", { exact: true }).waitFor();
        await generalLink.click();
        await savedButPending.waitFor();
        await page.evaluate(() => { window.settingsTest.failRestart = false; });
        await retryBackend.click();
        await page.getByText("設定を保存し、変換サーバーを再起動しました。", { exact: true }).waitFor();
        assert.equal(await page.evaluate(() => window.settingsTest.config.zenzai.backend), "vulkan");
        await page.getByRole("button", { name: "削除", exact: true }).click();
        await modelDownload.click();
        await page.getByText("取得済", { exact: true }).waitFor();
        await input.click();
        await page.getByLabel("句読点", { exact: true }).waitFor();
        await generalLink.click();
        await savedButPending.waitFor();
        assert.equal(await savedButPending.evaluate(node => node.getAttribute("role")), "status");
        await chooseBackend("CPU");
        await applyBackend.click();
        await page.getByText("設定を保存し、変換サーバーを再起動しました。", { exact: true }).waitFor();
        await page.getByLabel("変換プロファイル", { exact: true }).fill("latest profile");
        await page.getByRole("link", { name: /azooKeyについて/ }).click();
        await page.waitForFunction(() => window.settingsTest.config.zenzai.profile === "latest profile");
        await page.getByText("不具合報告・要望", { exact: true }).waitFor();
        assert.equal(await page.getByText(/Discord/).count(), 0);
        const github = page.locator('a[href="https://github.com/batao9/azooKey-Windows"]');
        const issues = page.locator('a[href="https://github.com/batao9/azooKey-Windows/issues"]');
        await github.click();
        await issues.click();
        assert.deepEqual(await page.evaluate(() => window.settingsTest.links), ["https://github.com/batao9/azooKey-Windows", "https://github.com/batao9/azooKey-Windows/issues"]);
        await page.evaluate(() => { window.settingsTest.failCheck = true; });
        await page.getByRole("button", { name: "更新を確認", exact: true }).click();
        await page.getByText("Error: mock update failure", { exact: true }).waitFor();
        assert.equal(await page.getByLabel("更新があります", { exact: true }).count(), 1);
        await screenshot("about-update");
        await page.evaluate(() => { window.settingsTest.failCheck = false; window.settingsTest.available = false; });
        await page.getByRole("button", { name: "更新を確認", exact: true }).click();
        await page.getByText("最新版を利用中です。", { exact: true }).waitFor();
        assert.equal(await page.getByLabel("更新があります", { exact: true }).count(), 0);

        await page.evaluate(() => { window.settingsTest.available = true; window.settingsTest.failStart = true; });
        await page.getByRole("button", { name: "更新を確認", exact: true }).click();
        const updateButton = page.getByRole("button", { name: "アップデート", exact: true });
        const recheckButton = page.getByRole("button", { name: "更新を確認", exact: true });
        await updateButton.click();
        await page.getByText("Error: mock updater launch failure", { exact: true }).waitFor();
        assert.ok(await updateButton.isEnabled(), "failed helper launches must allow retry");
        await page.evaluate(() => { window.settingsTest.failStart = false; window.settingsTest.holdStart = true; });
        await updateButton.click();
        await page.getByText("アップデートを開始中…", { exact: true }).waitFor();
        assert.ok(await updateButton.isDisabled());
        assert.ok(await recheckButton.isDisabled());
        await page.evaluate(() => { window.settingsTest.holdStart = false; });
        await page.getByText("アップデートを開始しました。完了までお待ちください。", { exact: true }).waitFor();
        assert.ok(await updateButton.isDisabled(), "successful helper launch must stay disabled until restart");
        assert.ok(await recheckButton.isDisabled(), "rechecking must not reset the launched state");
        await page.getByRole("link", { name: "入力と文字", exact: true }).click();
        await page.getByLabel("句読点", { exact: true }).waitFor();
        await page.getByRole("link", { name: /azooKeyについて/ }).click();
        await page.getByText("アップデートを開始しました。完了までお待ちください。", { exact: true }).waitFor();
        assert.ok(await updateButton.isDisabled(), "launch protection must survive navigation");
        await updateButton.evaluate((button) => button.click());
        await recheckButton.evaluate((button) => button.click());
        assert.equal(await page.evaluate(() => window.settingsTest.updateStarts), 2, "only the failed launch and its successful retry may invoke the backend");
        assert.equal(await page.getByLabel("更新があります", { exact: true }).count(), 1, "launching must not silently clear the update notification");

        await generalLink.click();
        await page.getByRole("heading", { name: "システム", exact: true }).waitFor();
        const defaultImeBanner = page.getByTestId("default-ime-banner");
        await defaultImeBanner.waitFor();
        const systemSection = page.locator("section.settings-section").filter({ has: page.getByRole("heading", { name: "システム", exact: true }) });
        await systemSection.getByText("azooKey は既定の IME ではありません。", { exact: true }).waitFor();
        const bannerSetButton = defaultImeBanner.getByRole("button", { name: "既定に設定", exact: true });
        const rowSetButton = systemSection.getByRole("button", { name: "既定に設定", exact: true });
        const openWindowsSettingsButton = systemSection.getByRole("button", { name: "Windows の設定", exact: true });
        assert.ok(await bannerSetButton.isEnabled());
        assert.ok(await rowSetButton.isEnabled());
        const writesBeforeDefaultIme = await page.evaluate(() => window.settingsTest.writes);

        // Partial failure shows message and allows retry without saving settings.json.
        await page.evaluate(() => { window.settingsTest.partialFailSetDefaultIme = true; });
        await bannerSetButton.click();
        await systemSection.getByRole("alert").filter({ hasText: "azooKey を有効にしましたが、既定の IME への変更を確認できませんでした。" }).waitFor();
        assert.ok(await bannerSetButton.isEnabled(), "partial failure must allow retry");

        // Double-click protection and confirmed readback transition to default, hiding the top banner.
        await page.evaluate(() => {
            window.settingsTest.partialFailSetDefaultIme = false;
            window.settingsTest.holdSetDefaultIme = true;
        });
        await bannerSetButton.click();
        const settingButton = defaultImeBanner.getByRole("button", { name: "設定中…", exact: true });
        await settingButton.waitFor();
        assert.ok(await settingButton.isDisabled());
        await settingButton.evaluate((button) => button.click());
        // Focus events during mutation must not race the active set_default_ime call.
        const statusCallsDuringMutation = await page.evaluate(() => {
            window.dispatchEvent(new Event("focus"));
            return window.settingsTest.defaultImeStatusCalls;
        });
        await page.evaluate(() => { window.settingsTest.holdSetDefaultIme = false; });
        await systemSection.getByText("設定済み", { exact: true }).waitFor();
        assert.equal(await defaultImeBanner.count(), 0, "slim banner must disappear once azooKey is default");
        assert.equal(await rowSetButton.count(), 0, "set button must not appear when already default");
        assert.equal(await page.evaluate(() => window.settingsTest.setDefaultImeCalls), 2, "only the partial-failure call and its single retry may run");
        assert.equal(await page.evaluate(() => window.settingsTest.defaultImeStatusCalls), statusCallsDuringMutation, "focus during mutation must not trigger a competing refresh");
        assert.equal(await page.evaluate(() => window.settingsTest.writes), writesBeforeDefaultIme, "default IME actions must not save settings.json");

        // Focus refresh updates status and discards stale out-of-order responses.
        await page.evaluate(() => {
            window.settingsTest.holdDefaultImeStatus = true;
            window.settingsTest.pendingDefaultImeStatusResolvers = [];
            window.dispatchEvent(new Event("focus"));
            window.dispatchEvent(new Event("focus"));
        });
        await page.waitForFunction(() => window.settingsTest.pendingDefaultImeStatusResolvers.length === 2);
        await page.evaluate(() => {
            const [older, newer] = window.settingsTest.pendingDefaultImeStatusResolvers;
            newer.resolve({ state: "not_default", registered: true, enabled: true, is_default: false, detail: null });
            older.resolve({ state: "default", registered: true, enabled: true, is_default: true, detail: null });
            window.settingsTest.holdDefaultImeStatus = false;
            window.settingsTest.pendingDefaultImeStatusResolvers = [];
        });
        await defaultImeBanner.waitFor();
        await systemSection.getByText("azooKey は既定の IME ではありません。", { exact: true }).waitFor();

        // Unregistered state hides banner and omits set button.
        await page.evaluate(() => {
            window.settingsTest.defaultImeStatus = { state: "not_registered", registered: false, enabled: false, is_default: false, detail: null };
            window.dispatchEvent(new Event("focus"));
        });
        await systemSection.getByText("azooKey が Windows に登録されていません。インストーラーを実行して登録してください。", { exact: true }).waitFor();
        assert.equal(await defaultImeBanner.count(), 0);
        assert.equal(await rowSetButton.count(), 0);

        // Unknown and error states expose retry button.
        await page.evaluate(() => {
            window.settingsTest.defaultImeStatus = { state: "unknown", registered: true, enabled: true, is_default: false, detail: "Windows から既定の IME を判別できませんでした。" };
            window.dispatchEvent(new Event("focus"));
        });
        await systemSection.getByRole("alert").filter({ hasText: "Windows から既定の IME を判別できませんでした。" }).waitFor();
        assert.ok(await systemSection.getByRole("button", { name: "再確認", exact: true }).isEnabled());
        assert.ok(await rowSetButton.isEnabled());

        await page.evaluate(() => {
            window.settingsTest.failDefaultImeStatus = true;
            window.dispatchEvent(new Event("focus"));
        });
        await systemSection.getByRole("alert").filter({ hasText: "mock default ime status failure" }).waitFor();
        assert.equal(await rowSetButton.count(), 0);
        await page.evaluate(() => {
            window.settingsTest.failDefaultImeStatus = false;
            window.settingsTest.defaultImeStatus = { state: "not_default", registered: true, enabled: true, is_default: false, detail: null };
        });
        await systemSection.getByRole("button", { name: "再確認", exact: true }).click();
        await systemSection.getByText("azooKey は既定の IME ではありません。", { exact: true }).waitFor();

        // Indeterminate setter rejection (e.g. readback failure after Windows state changed)
        // must discard stale pre-mutation status and expose a fresh recheck action.
        await page.evaluate(() => { window.settingsTest.failSetDefaultImeAfterMutation = true; });
        await rowSetButton.click();
        await systemSection.getByText("既定の IME を確認できませんでした。", { exact: true }).waitFor();
        await systemSection.getByRole("alert").filter({ hasText: "mock readback failure after mutation" }).waitFor();
        assert.equal(await systemSection.getByText("azooKey は既定の IME ではありません。", { exact: true }).count(), 0, "stale status must be invalidated after indeterminate setter failure");
        assert.equal(await rowSetButton.count(), 0, "setter stays unavailable until recheck resolves indeterminate state");
        await page.evaluate(() => { window.settingsTest.failSetDefaultImeAfterMutation = false; });
        await systemSection.getByRole("button", { name: "再確認", exact: true }).click();
        await systemSection.getByText("設定済み", { exact: true }).waitFor();
        assert.equal(await systemSection.getByRole("alert").filter({ hasText: "mock readback failure after mutation" }).count(), 0);

        // Tauri native window focus event also refreshes default IME status.
        await page.evaluate(async () => {
            window.settingsTest.defaultImeStatus = { state: "not_default", registered: true, enabled: true, is_default: false, detail: null };
            const focusListeners = Object.values(window.settingsTest.listeners).filter((listener) => listener.event === "tauri://focus");
            if (focusListeners.length < 1) throw new Error("expected tauri://focus listener for DefaultImeSection");
            await Promise.all(focusListeners.map((listener) => window.settingsTest.callbacks[listener.handler]({ event: listener.event, id: listener.handler, payload: {} })));
        });
        await defaultImeBanner.waitFor();

        // Opening Windows keyboard settings works and reports errors cleanly.
        await openWindowsSettingsButton.click();
        assert.equal(await page.evaluate(() => window.settingsTest.openKeyboardSettingsCalls), 1);
        await page.evaluate(() => { window.settingsTest.failOpenKeyboardSettings = true; });
        await openWindowsSettingsButton.click();
        await page.getByText("Windows のキーボード設定を開けませんでした", { exact: true }).waitFor();
        await page.evaluate(() => { window.settingsTest.failOpenKeyboardSettings = false; });

        // Live conversion reading height preview tracks slider adjustments in real time
        // without layout shifts or drag oscillation across the default value.
        await page.getByLabel("ライブ変換中の読みを表示", { exact: true }).waitFor();
        const readingSlider = page.locator("#reading-height");
        const readingPreview = page.getByTestId("reading-height-preview");
        const readingPill = page.getByTestId("reading-height-preview-pill");
        const readingSample = page.getByTestId("reading-height-preview-sample");
        const sliderRow = page.getByTestId("reading-height-slider-row");
        const resetReadingButton = page.getByRole("button", { name: "既定に戻す", exact: true });
        await readingPill.waitFor();
        await readingSlider.scrollIntoViewIfNeeded();
        assert.equal(await readingSlider.getAttribute("min"), "0");
        assert.equal(await readingSlider.getAttribute("max"), "16");
        assert.equal(await readingSlider.inputValue(), "4");
        assert.equal(await resetReadingButton.isDisabled(), true, "reset button stays mounted and disabled at default");

        // Measure pill bottom relative to the sample line top so scroll changes cannot bias geometry checks.
        const pillOffsetFromSample = async (pillLocator, sampleLocator) => {
            const [pillBox, sampleBox] = await Promise.all([pillLocator.boundingBox(), sampleLocator.boundingBox()]);
            return pillBox.y + pillBox.height - sampleBox.y;
        };

        const defaultOffset = await pillOffsetFromSample(readingPill, readingSample);
        // At 100% DPI and +4px default: stem bottom = sampleTop + 6px, pill bottom = sampleTop + 2px.
        assert.ok(
            Math.abs(defaultOffset - 2) <= 0.5,
            "pill bottom-to-sample top distance must match Rust desktop calculation without border drift",
        );

        const sliderBoxBefore = await readingSlider.boundingBox();
        const rowBoxBefore = await sliderRow.boundingBox();
        const previewBoxBefore = await readingPreview.boundingBox();

        // Sweep across the slider with mouse drag (passing through +4px default) and verify
        // monotonic movement with zero width/height/position jitter.
        const dragY = sliderBoxBefore.y + sliderBoxBefore.height / 2;
        await page.mouse.move(sliderBoxBefore.x + 2, dragY);
        await page.mouse.down();
        let previousValue = -1;
        let previousOffset = Number.POSITIVE_INFINITY;
        for (let step = 0; step <= 16; step += 1) {
            const x = sliderBoxBefore.x + 2 + ((sliderBoxBefore.width - 4) * step) / 16;
            await page.mouse.move(x, dragY);
            const currentValue = Number(await readingSlider.inputValue());
            const currentSliderBox = await readingSlider.boundingBox();
            const currentRowBox = await sliderRow.boundingBox();
            const currentPreviewBox = await readingPreview.boundingBox();
            const currentOffset = await pillOffsetFromSample(readingPill, readingSample);
            assert.ok(currentValue >= previousValue, `drag value must be monotonic (${previousValue} -> ${currentValue})`);
            assert.ok(currentOffset <= previousOffset + 0.5, "pill must move monotonically upward relative to sample line during rightward drag");
            assert.ok(Math.abs(currentSliderBox.width - sliderBoxBefore.width) <= 0.5, "slider track width must not shift");
            assert.ok(Math.abs(currentRowBox.height - rowBoxBefore.height) <= 0.5, "slider row height must not shift");
            assert.ok(Math.abs(currentPreviewBox.y - previewBoxBefore.y) <= 0.5, "preview box must not jump vertically");
            previousValue = currentValue;
            previousOffset = currentOffset;
        }
        await page.mouse.up();
        assert.equal(await readingSlider.inputValue(), "16");
        assert.equal(await resetReadingButton.isDisabled(), false);
        const maxOffset = await pillOffsetFromSample(readingPill, readingSample);
        assert.ok(maxOffset < defaultOffset, "raising slider must move reading preview pill upward");
        assert.ok(Math.abs(maxOffset - (-10)) <= 0.5, "at +16px (100% DPI), pill bottom must sit 10px above sample line top");

        await readingSlider.fill("0");
        const minOffset = await pillOffsetFromSample(readingPill, readingSample);
        assert.ok(minOffset > defaultOffset, "lowering slider must move reading preview pill downward");
        assert.ok(Math.abs(minOffset - 6) <= 0.5, "at 0px (100% DPI), pill bottom must sit 6px below sample line top");

        // Starting a new drag while an older slider save is in flight must not snap back.
        const waitForRender = () => page.evaluate(() => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve))));
        const writesBeforeSliderRace = await page.evaluate(() => window.settingsTest.writes);
        const completedBeforeSliderRace = await page.evaluate(() => window.settingsTest.completedWrites);
        await page.evaluate(() => { window.settingsTest.holdSave = true; });
        await readingSlider.fill("10");
        await readingSlider.dispatchEvent("pointerup");
        await page.waitForFunction((n) => window.settingsTest.writes > n, writesBeforeSliderRace);
        await readingSlider.fill("14");
        await page.evaluate(() => { window.settingsTest.holdSave = false; });
        await page.waitForFunction((n) => window.settingsTest.completedWrites > n, completedBeforeSliderRace);
        await waitForRender();
        assert.equal(await readingSlider.inputValue(), "14", "in-flight slider save completion must not overwrite newer drag value");
        const completedBeforeCommit14 = await page.evaluate(() => window.settingsTest.completedWrites);
        await readingSlider.dispatchEvent("pointerup");
        await page.waitForFunction((n) => window.settingsTest.completedWrites > n, completedBeforeCommit14);

        // An unrelated general-config save completing during an active drag must not overwrite the slider.
        const delayToggle = page.getByLabel("Space / Tab まで候補を非表示", { exact: true });
        const writesBeforeToggleRace = await page.evaluate(() => window.settingsTest.writes);
        const completedBeforeToggleRace = await page.evaluate(() => window.settingsTest.completedWrites);
        await page.evaluate(() => { window.settingsTest.holdSave = true; });
        await delayToggle.click();
        await page.waitForFunction((n) => window.settingsTest.writes > n, writesBeforeToggleRace);
        await readingSlider.fill("12");
        await page.evaluate(() => { window.settingsTest.holdSave = false; });
        await page.waitForFunction((n) => window.settingsTest.completedWrites > n, completedBeforeToggleRace);
        await waitForRender();
        assert.equal(await readingSlider.inputValue(), "12", "unrelated config save completion must not overwrite active drag");
        const completedBeforeCommit12 = await page.evaluate(() => window.settingsTest.completedWrites);
        await readingSlider.dispatchEvent("pointerup");
        await page.waitForFunction((n) => window.settingsTest.completedWrites > n, completedBeforeCommit12);
        // Restore delay toggle back to off.
        const completedBeforeRestoreToggle = await page.evaluate(() => window.settingsTest.completedWrites);
        await delayToggle.click();
        await page.waitForFunction((n) => window.settingsTest.completedWrites > n, completedBeforeRestoreToggle);

        // Failed reset restores the persisted value (12) and re-enables the reset button.
        const completedBeforeFailedReset = await page.evaluate(() => window.settingsTest.completedWrites);
        await page.evaluate(() => { window.settingsTest.failSave = true; });
        await resetReadingButton.click();
        await page.waitForFunction((n) => window.settingsTest.completedWrites > n, completedBeforeFailedReset);
        await page.waitForFunction(() => document.querySelector("#reading-height")?.value === "12");
        assert.equal(await resetReadingButton.isDisabled(), false, "reset button must remain enabled after failed reset");

        // Failed save must not overwrite a newer in-progress drag.
        const writesBeforeFailedDrag = await page.evaluate(() => window.settingsTest.writes);
        const completedBeforeFailedDrag = await page.evaluate(() => window.settingsTest.completedWrites);
        await page.evaluate(() => { window.settingsTest.holdSave = true; });
        await readingSlider.fill("8");
        await readingSlider.dispatchEvent("pointerup");
        await page.waitForFunction((n) => window.settingsTest.writes > n, writesBeforeFailedDrag);
        await readingSlider.fill("15");
        await page.evaluate(() => { window.settingsTest.holdSave = false; });
        await page.waitForFunction((n) => window.settingsTest.completedWrites > n, completedBeforeFailedDrag);
        await waitForRender();
        assert.equal(await readingSlider.inputValue(), "15", "failed older save must not overwrite newer drag value");
        await page.evaluate(() => { window.settingsTest.failSave = false; });

        // Queued reset while an earlier save is held must survive navigation and remount in order.
        const writesBeforeNavRace = await page.evaluate(() => window.settingsTest.writes);
        const completedBeforeNavRace = await page.evaluate(() => window.settingsTest.completedWrites);
        await page.evaluate(() => { window.settingsTest.holdSave = true; });
        await readingSlider.fill("10");
        await readingSlider.dispatchEvent("pointerup");
        await page.waitForFunction((n) => window.settingsTest.writes > n, writesBeforeNavRace);
        await resetReadingButton.click();
        await page.getByRole("link", { name: "入力と文字", exact: true }).click();
        await generalLink.click();
        await page.evaluate(() => { window.settingsTest.holdSave = false; });
        await page.waitForFunction((n) => window.settingsTest.completedWrites >= n + 2, completedBeforeNavRace);
        await readingPill.waitFor();
        assert.equal(await readingSlider.inputValue(), "4", "remounted page must observe queued reset after held save");
        assert.equal(
            await page.evaluate(() => window.settingsTest.config.general.live_conversion_reading_vertical_adjustment),
            4,
            "persisted config must reflect final queued reset value",
        );
        assert.equal(await resetReadingButton.isDisabled(), true);
        const offsetAfterReset = await pillOffsetFromSample(readingPill, readingSample);
        assert.ok(Math.abs(offsetAfterReset - defaultOffset) <= 0.5);

        // Verify high-DPI preview parity (125% and 150% scaling) with scroll-independent relative offsets.
        for (const [scaleFactor, expectedDefaultOffset, expectedMaxOffset] of [[1.25, 1.6, -10.4], [1.5, 2.0, -10.0]]) {
            const hidpiContext = await browser.newContext({ viewport: { width: 800, height: 600 }, deviceScaleFactor: scaleFactor });
            const hidpiPage = await hidpiContext.newPage();
            await hidpiPage.addInitScript(installMock);
            await hidpiPage.goto(`${base}/`);
            const hidpiPreview = hidpiPage.getByTestId("reading-height-preview");
            const hidpiSlider = hidpiPage.locator("#reading-height");
            const hidpiPill = hidpiPage.getByTestId("reading-height-preview-pill");
            const hidpiSample = hidpiPage.getByTestId("reading-height-preview-sample");
            await hidpiPill.waitFor();
            await hidpiSlider.scrollIntoViewIfNeeded();
            assert.equal(await hidpiPreview.getAttribute("data-scale-factor"), String(scaleFactor));
            const hidpiDefaultOffset = await pillOffsetFromSample(hidpiPill, hidpiSample);
            assert.ok(
                Math.abs(hidpiDefaultOffset - expectedDefaultOffset) <= 0.5,
                `at scale=${scaleFactor}, default pill bottom minus sample top must match ${expectedDefaultOffset}px (got ${hidpiDefaultOffset})`,
            );
            await hidpiSlider.fill("16");
            const hidpiMaxOffset = await pillOffsetFromSample(hidpiPill, hidpiSample);
            assert.ok(
                Math.abs(hidpiMaxOffset - expectedMaxOffset) <= 0.5,
                `at scale=${scaleFactor}, +16px pill bottom minus sample top must match ${expectedMaxOffset}px (got ${hidpiMaxOffset})`,
            );
            await hidpiContext.close();
        }
        await screenshot("general");

        await page.getByRole("link", { name: "入力と文字", exact: true }).click();
        await page.getByLabel("句読点", { exact: true }).waitFor();
        await screenshot("input");
        await page.getByRole("link", { name: "変換と学習", exact: true }).click();
        await page.getByLabel("英単語辞書", { exact: true }).waitFor();
        await page.getByLabel("学習と履歴の使用", { exact: true }).waitFor();
        await screenshot("conversion");
        await page.getByRole("link", { name: "詳細設定", exact: true }).click();
        await page.getByLabel("誤入力の補正", { exact: true }).waitFor();
        assert.equal(await page.getByLabel("Jev による候補選択", { exact: true }).count(), 0);
        assert.equal(await page.getByLabel("TypeSafe APIキー", { exact: true }).count(), 0);
        await screenshot("advanced");

        await page.getByRole("link", { name: "ユーザ辞書", exact: true }).click();
        for (const viewport of [{ width: 640, height: 480 }, { width: 400, height: 360 }]) {
            await page.setViewportSize(viewport);
            await page.getByRole("button", { name: "行を追加", exact: true }).click();
            await assertInViewport(page.getByRole("button", { name: "行を追加", exact: true }), page);
            await assertInViewport(page.getByRole("button", { name: "保存", exact: true }), page);
            await page.getByRole("button", { name: "設定メニューを開閉", exact: true }).click();
            await page.getByRole("link", { name: "キーとローマ字", exact: true }).click();
            await page.getByRole("button", { name: "破棄して移動", exact: true }).click();
            await page.getByRole("button", { name: "編集", exact: true }).click();
            await assertInViewport(page.getByRole("button", { name: "行を追加", exact: true }), page);
            await assertInViewport(page.getByRole("button", { name: "保存", exact: true }), page);
            await screenshot(`romaji-${viewport.width}`);
            await page.getByRole("button", { name: "キャンセル", exact: true }).click();
            await page.getByRole("button", { name: "設定メニューを開閉", exact: true }).click();
            await page.getByRole("link", { name: "ユーザ辞書", exact: true }).click();
        }
        await page.evaluate(() => { sessionStorage.setItem("failSettingsLoad", "true"); });
        await page.reload();
        await page.getByText("辞書設定の読み込みに失敗しました。", { exact: true }).waitFor();
        assert.ok(await page.getByRole("button", { name: "保存", exact: true }).isDisabled());
        await page.evaluate(() => sessionStorage.removeItem("failSettingsLoad"));
        await page.setViewportSize({ width: 800, height: 600 });
        await page.emulateMedia({ colorScheme: "dark" });
        await page.reload();
        await page.getByRole("textbox", { name: "1 行目の読み", exact: true }).waitFor();
        assert.ok(await page.locator("html").evaluate((element) => element.classList.contains("dark")));
        await screenshot("dictionary-dark");
        await emitClose();
        assert.equal(await page.evaluate(() => window.settingsTest.destroys), 1, "a clean editor closes normally");
        await page.getByRole("textbox", { name: "1 行目の読み", exact: true }).fill("みほぞん");
        await emitClose();
        await page.getByRole("alertdialog").waitFor();
        assert.equal(await page.evaluate(() => window.settingsTest.destroys), 1, "native close must not bypass dirty confirmation");
        await page.getByRole("button", { name: "編集を続ける", exact: true }).click();
        assert.equal(await page.getByRole("textbox", { name: "1 行目の読み", exact: true }).inputValue(), "みほぞん");
        await emitClose();
        await page.getByRole("alertdialog").waitFor();
        await page.keyboard.press("Escape");
        await page.getByRole("alertdialog").waitFor({ state: "hidden" });
        await emitClose();
        await page.getByRole("button", { name: "破棄して閉じる", exact: true }).click();
        assert.equal(await page.evaluate(() => window.settingsTest.destroys), 2);
        await page.reload();
        await page.getByLabel("1 行目の読み", { exact: true }).fill("みほぞん");
        const search = page.locator('input[type="search"]');
        await search.fill("単語12");
        const filtered = page.getByRole("textbox", { name: "13 行目の単語", exact: true });
        await filtered.fill("編集後");
        assert.equal(await filtered.inputValue(), "編集後");
        await search.fill("よみ13");
        await page.getByRole("button", { name: "14 行目を削除", exact: true }).click();
        await search.fill("");
        assert.equal(await page.getByLabel("14 行目の単語", { exact: true }).inputValue(), "単語14");
        const file = {
            name: "import.tsv", mimeType: "text/plain",
            buffer: Buffer.from(Array.from({ length: 980 }, (_, i) => `ついか${i}\t追加${i}`).join("\n")),
        };
        const fileInput = page.locator('input[type="file"]');
        await fileInput.setInputFiles(file);
        await page.getByRole("button", { name: "キャンセル", exact: true }).click();
        assert.equal(await filtered.inputValue(), "編集後");
        assert.equal(await page.getByLabel("1 行目の読み", { exact: true }).inputValue(), "みほぞん");
        await fileInput.setInputFiles(file);
        await page.getByText(/上限超過 4 件/).waitFor();
        await screenshot("dictionary-import");
        const importStart = performance.now();
        await page.getByRole("button", { name: "976 件を追加" }).click();
        await page.getByText("1000/1000").waitFor();
        await page.getByRole("button", { name: "次へ", exact: true }).click();
        await page.getByLabel("51 行目の単語", { exact: true }).waitFor();
        await search.fill("ついか975");
        await page.getByLabel("1000 行目の単語", { exact: true }).waitFor();
        console.log("Dictionary import, page change and search at 1,000 entries (ms)", performance.now() - importStart);
        await page.getByRole("button", { name: "保存", exact: true }).click();
        await page.getByText("ユーザ辞書を保存しました", { exact: true }).waitFor();
        await page.getByRole("button", { name: "エクスポート" }).click();
        const download = page.waitForEvent("download");
        await page.getByRole("button", { name: "Google 日本語入力" }).click();
        const exported = await readFile(await (await download).path(), "utf8");
        assert.equal(exported.trimEnd().split("\n").length, 1000);
        assert.ok(exported.includes("よみ12\t編集後") && exported.includes("ついか975\t追加975"));
        assert.ok(!exported.includes("よみ13\t単語13"));

        // Startup deep-link via --page=about navigates directly to /about.
        await page.evaluate(() => { sessionStorage.setItem("mockInitialRoute", "/about"); });
        await page.goto(`${base}/`);
        await page.getByRole("heading", { name: "バージョンと更新", exact: true }).waitFor();
        assert.ok(page.url().endsWith("/about"));
        await page.evaluate(() => sessionStorage.removeItem("mockInitialRoute"));

        assert.deepEqual(runtimeErrors, []);
    } finally {
        await browser.close();
        await server.close();
    }
});
