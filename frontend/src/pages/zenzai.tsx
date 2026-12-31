import { useEffect, useMemo, useRef, useState } from "react";
import { Channel, invoke } from "@tauri-apps/api/core";
import { AlertTriangle } from "lucide-react";
import { toast } from "sonner";
import { Textarea } from "@/components/ui/textarea";
import { Button } from "@/components/ui/button";
import { Switch } from "@/components/ui/switch";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { SettingsRow, SettingsSection } from "@/components/settings-section";
import { UnsavedChangesGuard } from "@/components/unsaved-changes-guard";
import { getZenzaiSettingsAfterPendingUpdates, restartConversionServer, saveConfigWithToast } from "@/lib/config";
import type { AppConfig } from "@/lib/config-schema";
import { createDebouncedSaver, type ConfigSaveState } from "@/lib/config-save-controller.js";

const PROFILE_SAVE_DELAY_MS = 500;
const MODEL_V35_XSMALL = "v3.5-xsmall";
const MODEL_V32_SMALL = "v3.2-small";

const isGpuBackend = (backend: string) => backend === "cuda" || backend === "vulkan";
const effectiveModel = (backend: string, model?: string) =>
    isGpuBackend(backend) || model === MODEL_V32_SMALL ? MODEL_V32_SMALL : MODEL_V35_XSMALL;

export const Zenzai = () => {
    const [value, setValue] = useState({ enable: false, profile: "", backend: "cpu", model: MODEL_V35_XSMALL });
    const [savedBackend, setSavedBackend] = useState("cpu");
    const [savedModel, setSavedModel] = useState(MODEL_V35_XSMALL);
    const preferredCpuModel = useRef(MODEL_V35_XSMALL);
    const [backendRestartPending, setBackendRestartPending] = useState(false);
    const [capability, setCapability] = useState({ cpu: false, cuda: false, vulkan: false });
    const [capabilityError, setCapabilityError] = useState(false);
    const [loadState, setLoadState] = useState<"loading" | "ready" | "error">("loading");
    const [loadAttempt, setLoadAttempt] = useState(0);
    const [backendApplyState, setBackendApplyState] = useState<"idle" | "applying" | "applied" | "error">("idle");
    const isApplyingBackend = backendApplyState === "applying";
    const gpu = isGpuBackend(value.backend);
    const effectiveSavedModel = effectiveModel(savedBackend, savedModel);
    const selectionDirty = loadState === "ready"
        && (value.backend !== savedBackend || value.model !== effectiveSavedModel);
    const needsV32 = value.model === MODEL_V32_SMALL;
    const showCpuV32Hint = value.backend === "cpu" && value.model === MODEL_V32_SMALL;
    const [model, setModel] = useState<[boolean, boolean, string]>();
    const [progress, setProgress] = useState<number | null>(null);
    const [deleting, setDeleting] = useState(false);
    const [modelError, setModelError] = useState("");
    const [modelChanged, setModelChanged] = useState(false);
    const downloadingRef = useRef<string | null>(null);
    const cancelled = useRef(false);
    const cancelDownload = () => {
        cancelled.current = true;
        const id = downloadingRef.current;
        if (id) void invoke("cancel_gpu_model", { id }).catch(() => {});
    };
    const modelRequest = useRef(0);
    const refreshModel = async () => {
        const request = ++modelRequest.current;
        const status = await invoke<[boolean, boolean, string]>("gpu_model_status");
        if (request === modelRequest.current) setModel(status);
        return status;
    };
    useEffect(() => {
        if (loadState !== "ready") return;
        void refreshModel().catch(() => setModelError("モデルの保存先を確認できません。"));
        return () => { modelRequest.current++; };
    }, [loadState]);
    useEffect(() => () => {
        if (downloadingRef.current) {
            cancelDownload();
        }
    }, []);
    const changeModel = async (remove: boolean) => {
        setModelError("");
        const channel = remove ? null : new Channel<number>();
        if (remove) {
            setDeleting(true);
        } else {
            downloadingRef.current = crypto.getRandomValues(new Uint32Array(4)).join("-");
            cancelled.current = false;
            setProgress(0);
            if (channel) channel.onmessage = (percent) => {
                // Registration can finish after the first cancellation request.
                if (cancelled.current && percent === 0) cancelDownload();
                if (!cancelled.current) setProgress(percent);
            };
        }
        try {
            if (remove) {
                await invoke("delete_gpu_model");
                const updated = await refreshModel();
                setModelChanged(updated[0]);
                const saved = await getZenzaiSettingsAfterPendingUpdates().catch(() => null);
                if (saved) setBackendRestartPending(saved.backend_restart_pending);
            } else {
                await invoke("download_gpu_model", { id: downloadingRef.current, progress: channel });
                setModelChanged(true);
                await refreshModel();
            }
        } catch (error) {
            if (error === "cancelled") {
                setModelError("ダウンロードを中止しました。");
            } else if (remove) {
                setModelError("モデルを削除できませんでした。使用中の場合は先に Zenz v3.5-xsmall に切り替えて適用するか、Zenzai をオフにしてください。");
            } else {
                setModelError("モデルを変更できませんでした。接続と空き容量を確認して再試行してください。");
            }
        } finally {
            if (remove) {
                setDeleting(false);
            } else {
                downloadingRef.current = null;
                // Tauri delivers channel messages independently of the command result.
                if (channel) channel.onmessage = () => {};
                setProgress(null);
            }
        }
    };
    const isBackendSupported = (value.backend === "cpu" && capability.cpu)
        || (value.backend === "cuda" && capability.cuda)
        || (value.backend === "vulkan" && capability.vulkan);
    const deleteBlockedByRestart = !value.enable && backendRestartPending;
    const canDeleteModel = !isApplyingBackend && !deleting && progress === null && !deleteBlockedByRestart;
    const canApplySelection = !isApplyingBackend && !capabilityError && isBackendSupported
        && progress === null && !deleting && (!needsV32 || model?.[0] === true)
        && (selectionDirty || backendRestartPending || (needsV32 && modelChanged));
    const showPendingRestart = backendRestartPending && !selectionDirty && (!needsV32 || model?.[0] === true);
    const [profileSaveState, setProfileSaveState] = useState<ConfigSaveState>("saved");
    const profileEdited = useRef(false);
    const profileSaver = useMemo(() => createDebouncedSaver<string, AppConfig | null>({
        delayMs: PROFILE_SAVE_DELAY_MS,
        onStateChange: setProfileSaveState,
        save: (profile) => saveConfigWithToast((config) => { config.zenzai.profile = profile; }),
    }), []);

    useEffect(() => {
        let cancelled = false;
        profileSaver.resume();
        setLoadState("loading");
        getZenzaiSettingsAfterPendingUpdates().then((data) => {
            if (cancelled) return;
            const zenzai = data.zenzai;
            if (!zenzai || typeof zenzai.enable !== "boolean" || typeof zenzai.profile !== "string" || typeof zenzai.backend !== "string") {
                throw new Error("Zenzaiの設定が不正です");
            }
            const resolvedModel = effectiveModel(zenzai.backend, zenzai.model);
            preferredCpuModel.current = zenzai.backend === "cpu" ? resolvedModel : MODEL_V35_XSMALL;
            setValue((previous) => ({
                enable: zenzai.enable,
                profile: profileEdited.current ? previous.profile : zenzai.profile,
                backend: zenzai.backend,
                model: resolvedModel,
            }));
            setSavedBackend(zenzai.backend);
            setSavedModel(resolvedModel);
            setBackendRestartPending(data.backend_restart_pending);
            setLoadState("ready");
        }).catch(() => { if (!cancelled) setLoadState("error"); });
        setCapabilityError(false);
        invoke<typeof capability>("check_capability").then((data) => {
            if (!cancelled) setCapability(data);
        }).catch(() => { if (!cancelled) setCapabilityError(true); });
        return () => {
            cancelled = true;
            void profileSaver.dispose();
        };
    }, [profileSaver, loadAttempt]);

    const handleZenzaiChange = async (enable: boolean) => {
        setBackendApplyState("applying");
        const data = await saveConfigWithToast((config) => { config.zenzai.enable = enable; });
        if (data) {
            const nextSavedModel = effectiveModel(data.zenzai.backend, data.zenzai.model);
            setValue((previous) => ({ ...previous, enable: data.zenzai.enable }));
            setSavedBackend(data.zenzai.backend);
            setSavedModel(nextSavedModel);
            // Always decide restart from saved config, not unsaved draft state.
            if (nextSavedModel === MODEL_V32_SMALL) {
                try {
                    await restartConversionServer();
                    setBackendRestartPending(false);
                    setModelChanged(false);
                } catch {
                    setBackendRestartPending(true);
                    toast.error("変換サーバーを再起動できませんでした。「適用を再試行」を押してください。");
                }
            }
        }
        setBackendApplyState("idle");
    };
    const handleProfileChange = (event: React.ChangeEvent<HTMLTextAreaElement>) => {
        const profile = event.target.value;
        profileEdited.current = true;
        setValue((previous) => ({ ...previous, profile }));
        profileSaver.schedule(profile);
    };
    const handleBackendChange = (backend: string) => {
        const nextModel = isGpuBackend(backend) ? MODEL_V32_SMALL : preferredCpuModel.current;
        setValue((previous) => ({ ...previous, backend, model: nextModel }));
        setBackendApplyState("idle");
    };
    const handleModelChange = (nextModel: string) => {
        if (isApplyingBackend || progress !== null || deleting) return;
        if (gpu && nextModel === MODEL_V35_XSMALL) return;
        if (!gpu) preferredCpuModel.current = nextModel;
        setValue((previous) => ({ ...previous, model: nextModel }));
        setBackendApplyState("idle");
    };
    const retryDisabledRestart = async () => {
        if (isApplyingBackend || !backendRestartPending) return;
        setBackendApplyState("applying");
        try {
            const restarted = await restartConversionServer();
            setBackendRestartPending(false);
            setModelChanged(false);
            setBackendApplyState(restarted ? "applied" : "idle");
        } catch (error) {
            const saved = await getZenzaiSettingsAfterPendingUpdates().catch(() => null);
            if (saved) setBackendRestartPending(saved.backend_restart_pending);
            setBackendApplyState("error");
            toast.error("変換サーバーの再起動に失敗しました", {
                description: error instanceof Error ? error.message : String(error),
                duration: 10000,
            });
        }
    };
    const applySelection = async () => {
        if (!canApplySelection) return;
        setBackendApplyState("applying");
        // Enqueue any pending profile edit before saving the selection and restarting.
        void profileSaver.flush();
        try {
            const passSelection = selectionDirty || backendRestartPending;
            const restarted = await restartConversionServer(
                passSelection ? value.backend : undefined,
                passSelection ? value.model : undefined,
            );
            setSavedBackend(value.backend);
            setSavedModel(value.model);
            setModelChanged(false);
            setBackendRestartPending(false);
            setBackendApplyState(restarted ? "applied" : "idle");
        } catch (error) {
            // Saving and restarting are separate operations. A failed restart can
            // leave a saved value that should remain retryable after navigation.
            const saved = await getZenzaiSettingsAfterPendingUpdates().catch(() => null);
            if (saved) {
                setSavedBackend(saved.zenzai.backend);
                setSavedModel(effectiveModel(saved.zenzai.backend, saved.zenzai.model));
                setBackendRestartPending(saved.backend_restart_pending);
            }
            setBackendApplyState("error");
            toast.error("設定の適用に失敗しました", {
                description: error instanceof Error ? error.message : String(error),
                duration: 10000,
            });
        }
    };

    const busyControls = isApplyingBackend || progress !== null || deleting;

    return (
        <SettingsSection title="Zenzai">
            <UnsavedChangesGuard dirty={(selectionDirty || progress !== null) && !isApplyingBackend} />
            {loadState !== "ready" ? <div className="p-4 space-y-2" role="status">
                <p className={loadState === "error" ? "text-sm text-destructive" : "settings-description"}>
                    {loadState === "error" ? "Zenzaiの設定を読み込めませんでした。" : "設定を読み込んでいます…"}
                </p>
                {loadState === "error" && <Button variant="outline" onClick={() => setLoadAttempt((attempt) => attempt + 1)}>再試行</Button>}
            </div> : <>
                <SettingsRow label="Zenzaiを使う" description="AIモデルを使って変換精度を高めます。" htmlFor="zenzai-enable">
                    <Switch id="zenzai-enable" checked={value.enable} disabled={busyControls} onCheckedChange={(enable) => void handleZenzaiChange(enable)} />
                </SettingsRow>
                {!value.enable && (backendRestartPending || model?.[1] || modelError) && <div className="settings-subgroup">
                    {backendRestartPending && <div className="flex flex-wrap items-center justify-between gap-3 px-4 py-3 border-t border-border">
                        <p className="settings-description" role="status">変換サーバーの再起動待ちです。「適用を再試行」を押してください。</p>
                        <Button variant="outline" size="sm" disabled={isApplyingBackend} onClick={() => void retryDisabledRestart()}>
                            {isApplyingBackend ? "再起動中…" : "適用を再試行"}
                        </Button>
                    </div>}
                    {model?.[1] && <div className="flex flex-wrap items-center justify-between gap-3 px-4 py-3 border-t border-border">
                        <div className="flex items-center gap-2 min-w-0">
                            <span className="text-sm font-medium">Zenz v3.2-small</span>
                            <span className="rounded-full border border-emerald-500/35 bg-emerald-500/10 px-2 py-0.5 text-[11px] font-medium text-emerald-600 dark:text-emerald-400">取得済</span>
                        </div>
                        <Button variant="ghost" size="sm" disabled={!canDeleteModel} onClick={() => void changeModel(true)}>
                            {deleting ? "削除中…" : "削除"}
                        </Button>
                    </div>}
                    {modelError && <p className="px-4 pb-3 text-xs text-destructive" role="alert">{modelError}</p>}
                </div>}
                {value.enable && <div className="settings-subgroup">
                    <SettingsRow label="バックエンド" htmlFor="zenzai-backend">
                        <Select value={value.backend} disabled={capabilityError || busyControls} onValueChange={handleBackendChange}>
                            <SelectTrigger id="zenzai-backend"><SelectValue placeholder="バックエンドを選択" /></SelectTrigger>
                            <SelectContent>
                                <SelectItem value="cpu" disabled={!capability.cpu}>CPU{!capability.cpu && " — AVX 対応 CPU が必要"}</SelectItem>
                                <SelectItem value="cuda" disabled={!capability.cuda}>CUDA (NVIDIA GPU){!capability.cuda && " — CUDA Toolkit 12 が必要"}</SelectItem>
                                <SelectItem value="vulkan" disabled={!capability.vulkan}>Vulkan{!capability.vulkan && " — このPCでは未対応"}</SelectItem>
                            </SelectContent>
                        </Select>
                    </SettingsRow>
                    {capabilityError && <p className="px-4 pb-3 text-xs text-destructive" role="alert">バックエンドの対応状況を取得できませんでした。</p>}

                    <div className="border-y border-border px-4 py-3.5 space-y-3">
                        <p className="text-sm font-medium">モデル</p>
                        <div className="grid gap-2" role="radiogroup" aria-label="モデル">
                            <div
                                className={`flex flex-wrap items-center gap-3 rounded-md border px-3.5 py-2.5 transition-colors ${
                                    value.model === MODEL_V35_XSMALL
                                        ? "border-primary bg-primary/5"
                                        : "border-border bg-background hover:border-ring/60"
                                } ${gpu || busyControls ? "opacity-45" : ""}`}
                            >
                                <div
                                    role="radio"
                                    aria-label="Zenz v3.5-xsmall"
                                    aria-checked={value.model === MODEL_V35_XSMALL}
                                    aria-disabled={gpu || busyControls}
                                    tabIndex={gpu || busyControls ? -1 : 0}
                                    onClick={() => handleModelChange(MODEL_V35_XSMALL)}
                                    onKeyDown={(event) => {
                                        if (event.key === " " || event.key === "Enter") {
                                            event.preventDefault();
                                            handleModelChange(MODEL_V35_XSMALL);
                                        }
                                    }}
                                    className={`flex min-w-0 flex-1 items-center gap-3 ${gpu || busyControls ? "cursor-not-allowed" : "cursor-pointer"}`}
                                >
                                    <span
                                        aria-hidden="true"
                                        className={`grid size-4 shrink-0 place-items-center rounded-full border ${
                                            value.model === MODEL_V35_XSMALL ? "border-primary" : "border-muted-foreground"
                                        }`}
                                    >
                                        {value.model === MODEL_V35_XSMALL && <span className="size-2 rounded-full bg-primary" />}
                                    </span>
                                    <div className="min-w-0 flex-1 space-y-0.5">
                                        <div className="flex flex-wrap items-center gap-1.5">
                                            <span className="text-sm font-semibold">Zenz v3.5-xsmall</span>
                                            <span className="rounded-full border border-sky-500/35 bg-sky-500/10 px-2 py-0.5 text-[11px] font-medium text-sky-600 dark:text-sky-400">CPU専用</span>
                                        </div>
                                        <p className="text-xs text-muted-foreground">高速で軽量な標準モデル</p>
                                    </div>
                                </div>
                                <span className="rounded-full border border-border bg-secondary px-2 py-0.5 text-[11px] font-medium text-muted-foreground">同梱</span>
                            </div>

                            <div
                                className={`overflow-hidden rounded-md border transition-colors ${
                                    value.model === MODEL_V32_SMALL
                                        ? "border-primary bg-primary/5"
                                        : "border-border bg-background hover:border-ring/60"
                                }`}
                            >
                                <div className="flex flex-wrap items-center gap-3 px-3.5 py-2.5">
                                    <div
                                        role="radio"
                                        aria-label="Zenz v3.2-small"
                                        aria-checked={value.model === MODEL_V32_SMALL}
                                        aria-disabled={busyControls}
                                        tabIndex={busyControls ? -1 : 0}
                                        onClick={() => handleModelChange(MODEL_V32_SMALL)}
                                        onKeyDown={(event) => {
                                            if (event.key === " " || event.key === "Enter") {
                                                event.preventDefault();
                                                handleModelChange(MODEL_V32_SMALL);
                                            }
                                        }}
                                        className={`flex min-w-0 flex-1 items-center gap-3 ${busyControls ? "cursor-default" : "cursor-pointer"}`}
                                    >
                                        <span
                                            aria-hidden="true"
                                            className={`grid size-4 shrink-0 place-items-center rounded-full border ${
                                                value.model === MODEL_V32_SMALL ? "border-primary" : "border-muted-foreground"
                                            }`}
                                        >
                                            {value.model === MODEL_V32_SMALL && <span className="size-2 rounded-full bg-primary" />}
                                        </span>
                                        <div className="min-w-0 flex-1 space-y-0.5">
                                            <span className="text-sm font-semibold">Zenz v3.2-small</span>
                                            <p className="text-xs text-muted-foreground">右文脈を考慮した変換（CPU / GPU 対応）</p>
                                        </div>
                                    </div>
                                    <div className="flex items-center gap-2 shrink-0">
                                        {progress !== null ? <>
                                            <progress value={progress} max={100} className="w-20 h-2" />
                                            <span className="text-xs tabular-nums text-muted-foreground">{progress}%</span>
                                            <Button variant="outline" size="sm" onClick={cancelDownload}>中止</Button>
                                        </> : <>
                                            {model && !model[0] && (
                                                <Button
                                                    variant={value.model === MODEL_V32_SMALL ? "default" : "outline"}
                                                    size="sm"
                                                    disabled={isApplyingBackend || deleting}
                                                    onClick={() => void changeModel(false)}
                                                >
                                                    ダウンロード (70.45 MiB)
                                                </Button>
                                            )}
                                            {model?.[0] && (
                                                <span className="rounded-full border border-emerald-500/35 bg-emerald-500/10 px-2 py-0.5 text-[11px] font-medium text-emerald-600 dark:text-emerald-400">取得済</span>
                                            )}
                                            {model?.[1] && (
                                                <Button
                                                    variant="ghost"
                                                    size="sm"
                                                    disabled={!canDeleteModel}
                                                    onClick={() => void changeModel(true)}
                                                >
                                                    {deleting ? "削除中…" : "削除"}
                                                </Button>
                                            )}
                                        </>}
                                    </div>
                                </div>
                                {showCpuV32Hint && (
                                    <div
                                        role="status"
                                        className="flex flex-wrap items-center gap-2 border-t border-amber-500/25 bg-amber-500/10 px-3.5 py-2 pl-10 text-xs"
                                    >
                                        <AlertTriangle className="size-3.5 shrink-0 text-amber-500" aria-hidden="true" />
                                        <span className="flex-1 min-w-0">CPU では高速・軽量な Zenz v3.5-xsmall がおすすめです</span>
                                        <Button
                                            variant="outline"
                                            size="sm"
                                            className="h-7 px-2.5 text-xs"
                                            disabled={busyControls}
                                            onClick={() => handleModelChange(MODEL_V35_XSMALL)}
                                        >
                                            v3.5 を選ぶ
                                        </Button>
                                    </div>
                                )}
                            </div>
                        </div>
                        {modelError && <p className="text-xs text-destructive" role="alert">{modelError}</p>}

                        <div className="flex flex-wrap items-center justify-end gap-3 pt-1">
                            {backendApplyState === "applied" && <p className="settings-description mr-auto" role="status">設定を保存し、変換サーバーを再起動しました。</p>}
                            {showPendingRestart && !isApplyingBackend && <p className="settings-description mr-auto" role="status">変換サーバーの再起動待ちです。「適用を再試行」を押してください。</p>}
                            {backendApplyState === "error" && (!showPendingRestart || selectionDirty) && <p className="mr-auto text-xs text-destructive" role="alert">設定を適用できませんでした。もう一度「保存して適用」を押してください。</p>}
                            {backendApplyState === "idle" && !showPendingRestart && (
                                <p className="settings-description mr-auto">
                                    {selectionDirty ? "バックエンド・モデルの変更を反映するには適用してください。" : "バックエンド・モデルの変更後に適用します。"}
                                </p>
                            )}
                            <Button variant={canApplySelection ? "default" : "outline"} onClick={() => void applySelection()} disabled={!canApplySelection}>
                                {isApplyingBackend ? "再起動中…" : showPendingRestart ? "適用を再試行" : "保存して適用"}
                            </Button>
                        </div>
                    </div>

                    <SettingsRow label="変換プロファイル" description="名前・専門分野などを変換に反映します。" htmlFor="zenzai-profile">
                        <div className="w-full space-y-2">
                            <Textarea id="zenzai-profile" placeholder="例）山田太郎、数学科の学生。" value={value.profile}
                                disabled={isApplyingBackend}
                                aria-invalid={profileSaveState === "error"}
                                aria-describedby={profileSaveState === "error" ? "zenzai-profile-error" : undefined}
                                onChange={handleProfileChange} onBlur={() => { void profileSaver.flush(); }} />
                            {profileSaveState === "error" && <p id="zenzai-profile-error" className="text-xs text-destructive" role="alert">
                                保存できませんでした。入力内容は保持されています。
                            </p>}
                        </div>
                    </SettingsRow>
                </div>}
            </>}
        </SettingsSection>
    );
};
