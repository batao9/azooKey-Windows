import { useEffect, useMemo, useRef, useState } from "react";
import { Channel, invoke } from "@tauri-apps/api/core";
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

export const Zenzai = () => {
    const [value, setValue] = useState({ enable: false, profile: "", backend: "" });
    const [savedBackend, setSavedBackend] = useState("");
    const [backendRestartPending, setBackendRestartPending] = useState(false);
    const [capability, setCapability] = useState({ cpu: false, cuda: false, vulkan: false });
    const [capabilityError, setCapabilityError] = useState(false);
    const [loadState, setLoadState] = useState<"loading" | "ready" | "error">("loading");
    const [loadAttempt, setLoadAttempt] = useState(0);
    const [backendApplyState, setBackendApplyState] = useState<"idle" | "applying" | "applied" | "error">("idle");
    const isApplyingBackend = backendApplyState === "applying";
    const backendDirty = loadState === "ready" && value.backend !== savedBackend;
    const gpu = value.backend === "cuda" || value.backend === "vulkan";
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
        setModel(undefined);
        if (gpu && value.enable) void refreshModel().catch(() => setModelError("モデルの保存先を確認できません。"));
        return () => { modelRequest.current++; };
    }, [gpu, value.enable]);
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
                if (!updated[0] && savedBackend !== "cpu") setBackendRestartPending(false);
            } else {
                await invoke("download_gpu_model", { id: downloadingRef.current, progress: channel });
                setModelChanged(true);
                await refreshModel();
            }
        } catch (error) {
            if (error === "cancelled") {
                setModelError("ダウンロードを中止しました。");
            } else if (remove) {
                setModelError("モデルを削除できませんでした。使用中の場合は先に CPU に切り替えて適用してください。");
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
    const canApplyBackend = !isApplyingBackend && !capabilityError && isBackendSupported
        && progress === null && !deleting && (!gpu || model?.[0] === true)
        && (backendDirty || backendRestartPending || (gpu && modelChanged));
    const showPendingRestart = backendRestartPending && !backendDirty && (!gpu || model?.[0] === true);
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
            setValue((previous) => ({
                enable: zenzai.enable,
                profile: profileEdited.current ? previous.profile : zenzai.profile,
                backend: zenzai.backend,
            }));
            setSavedBackend(zenzai.backend);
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
        if (data) setValue((previous) => ({ ...previous, enable: data.zenzai.enable }));
        if (data && data.zenzai.backend !== "cpu") {
            try {
                await restartConversionServer();
                setBackendRestartPending(false);
                setModelChanged(false);
            } catch {
                setBackendRestartPending(true);
                toast.error("変換サーバーを再起動できませんでした。Zenzai のオン・オフを切り替え直してください。");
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
        setValue((previous) => ({ ...previous, backend }));
        setBackendApplyState("idle");
    };
    const applyBackend = async () => {
        if (!canApplyBackend) return;
        setBackendApplyState("applying");
        // Enqueue any pending profile edit before saving the backend and restarting.
        void profileSaver.flush();
        try {
            const restarted = await restartConversionServer(backendDirty || backendRestartPending ? value.backend : undefined);
            setSavedBackend(value.backend);
            setModelChanged(false);
            setBackendRestartPending(false);
            setBackendApplyState(restarted ? "applied" : "idle");
        } catch (error) {
            // Saving and restarting are separate operations. A failed restart can
            // leave a saved value that should remain retryable after navigation.
            const saved = await getZenzaiSettingsAfterPendingUpdates().catch(() => null);
            if (saved) {
                setSavedBackend(saved.zenzai.backend);
                setBackendRestartPending(saved.backend_restart_pending);
            }
            setBackendApplyState("error");
            toast.error("バックエンドの適用に失敗しました", {
                description: error instanceof Error ? error.message : String(error),
                duration: 10000,
            });
        }
    };

    return (
        <SettingsSection title="Zenzai">
            <UnsavedChangesGuard dirty={(backendDirty || progress !== null) && !isApplyingBackend} />
            {loadState !== "ready" ? <div className="p-4 space-y-2" role="status">
                <p className={loadState === "error" ? "text-sm text-destructive" : "settings-description"}>
                    {loadState === "error" ? "Zenzaiの設定を読み込めませんでした。" : "設定を読み込んでいます…"}
                </p>
                {loadState === "error" && <Button variant="outline" onClick={() => setLoadAttempt((attempt) => attempt + 1)}>再試行</Button>}
            </div> : <>
                <SettingsRow label="Zenzaiを使う" description="AIモデルを使って変換精度を高めます。" htmlFor="zenzai-enable">
                    <Switch id="zenzai-enable" checked={value.enable} disabled={isApplyingBackend || progress !== null || deleting} onCheckedChange={(enable) => void handleZenzaiChange(enable)} />
                </SettingsRow>
                {value.enable && <div className="settings-subgroup">
                    <SettingsRow label="バックエンド" htmlFor="zenzai-backend">
                        <Select value={value.backend} disabled={capabilityError || isApplyingBackend || progress !== null || deleting} onValueChange={handleBackendChange}>
                            <SelectTrigger id="zenzai-backend"><SelectValue placeholder="バックエンドを選択" /></SelectTrigger>
                            <SelectContent>
                                <SelectItem value="cpu" disabled={!capability.cpu}>CPU{!capability.cpu && " — AVX 対応 CPU が必要"}</SelectItem>
                                <SelectItem value="cuda" disabled={!capability.cuda}>CUDA (NVIDIA GPU){!capability.cuda && " — CUDA Toolkit 12 が必要"}</SelectItem>
                                <SelectItem value="vulkan" disabled={!capability.vulkan}>Vulkan{!capability.vulkan && " — このPCでは未対応"}</SelectItem>
                            </SelectContent>
                        </Select>
                    </SettingsRow>
                    {capabilityError && <p className="px-4 pb-3 text-xs text-destructive" role="alert">バックエンドの対応状況を取得できませんでした。</p>}
                    {value.backend === "cpu" && <p className="settings-description px-4 pb-3">
                        同梱の Zenz v3.5-xsmall（CC BY-SA 4.0）を使用します。AVX 非対応の場合は標準変換を使います。
                    </p>}
                    {gpu && <div className="settings-description px-4 pb-3 space-y-2">
                        <p>Zenz v3.2-small（70.45 MiB・CC BY-SA 4.0）は右文脈に対応します。未取得時は CPU、AVX 非対応時は標準変換を使います。</p>
                        {model && <p className="break-all">{model[0] ? "検証済み" : "保存先"}：{model[2]}</p>}
                        {progress !== null ? <><progress value={progress} max={100} /> {progress}%
                            <Button variant="outline" onClick={cancelDownload}>中止</Button></> :
                            <>{model && !model[0] && <Button disabled={isApplyingBackend || deleting} onClick={() => void changeModel(false)}>ダウンロード</Button>}
                            {model?.[1] && <Button disabled={isApplyingBackend || deleting} onClick={() => void changeModel(true)}>ユーザーモデルを削除</Button>}</>}
                        <p>取得後は「保存して適用」を押してください。削除は次のサーバー起動時に反映されます。</p>
                        {modelError && <p role="alert">{modelError}</p>}
                    </div>}
                    <SettingsRow label="バックエンドの適用" description="選択したバックエンドを保存し、変換サーバーを再起動します。入力中の文字を確定してから実行してください。">
                        <Button variant="outline" onClick={() => void applyBackend()} disabled={!canApplyBackend}>
                            {isApplyingBackend ? "再起動中…" : showPendingRestart ? "適用を再試行" : "保存して適用"}
                        </Button>
                    </SettingsRow>
                    {backendApplyState === "applied" && <p className="settings-description px-4 pb-3" role="status">設定を保存し、変換サーバーを再起動しました。</p>}
                    {showPendingRestart && !isApplyingBackend && <p className="settings-description px-4 pb-3" role="status">変換サーバーの再起動待ちです。「適用を再試行」を押してください。</p>}
                    {backendApplyState === "error" && (!showPendingRestart || backendDirty) && <p className="px-4 pb-3 text-xs text-destructive" role="alert">バックエンドを適用できませんでした。もう一度「保存して適用」を押してください。</p>}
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
