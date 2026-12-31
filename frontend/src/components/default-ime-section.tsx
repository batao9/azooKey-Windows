import { useCallback, useEffect, useRef, useState } from "react";
import { invoke, isTauri } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { Info } from "lucide-react";
import { toast } from "sonner";

import { Button } from "@/components/ui/button";
import { SettingsRow, SettingsSection } from "@/components/settings-section";

export type DefaultImeState = "default" | "not_default" | "not_registered" | "unknown";

export type DefaultImeStatus = {
    state: DefaultImeState;
    registered: boolean;
    enabled: boolean;
    is_default: boolean;
    detail?: string | null;
};

type SetDefaultImeResponse = {
    applied: boolean;
    enabled_now: boolean;
    status: DefaultImeStatus;
    message?: string | null;
};

export type DefaultImeController = {
    status: DefaultImeStatus | null;
    loading: boolean;
    applying: boolean;
    openingSettings: boolean;
    loadError: string | null;
    actionError: string | null;
    canSetDefault: boolean;
    canRecheck: boolean;
    alertMessage: string | null;
    statusSummary: string;
    refreshStatus: (options?: { silent?: boolean }) => Promise<void>;
    applyDefaultIme: () => Promise<void>;
    openWindowsSettings: () => Promise<void>;
};

function statusText(
    status: DefaultImeStatus | null,
    loading: boolean,
    loadError: string | null,
    actionError: string | null,
): string {
    if (loading && !status && !loadError && !actionError) {
        return "既定の IME を確認しています…";
    }
    if (loadError || (!status && actionError)) {
        return "既定の IME を確認できませんでした。";
    }
    switch (status?.state) {
        case "default":
            return "azooKey が既定の IME に設定されています。別の IME に戻す場合は Windows の設定から変更できます。";
        case "not_default":
            return "azooKey は既定の IME ではありません。";
        case "not_registered":
            return "azooKey が Windows に登録されていません。インストーラーを実行して登録してください。";
        case "unknown":
            return "既定の IME を確認できませんでした。";
        default:
            return "既定の IME を確認しています…";
    }
}

export function useDefaultIme(enabled = true): DefaultImeController {
    const [status, setStatus] = useState<DefaultImeStatus | null>(null);
    const [loading, setLoading] = useState(enabled);
    const [applying, setApplying] = useState(false);
    const [openingSettings, setOpeningSettings] = useState(false);
    const [loadError, setLoadError] = useState<string | null>(null);
    const [actionError, setActionError] = useState<string | null>(null);

    const mountedRef = useRef(true);
    const applyingRef = useRef(false);
    const requestIdRef = useRef(0);

    const refreshStatus = useCallback(async (options?: { silent?: boolean }) => {
        if (applyingRef.current) return;
        const requestId = ++requestIdRef.current;
        if (!options?.silent) {
            setLoading(true);
        }
        try {
            const nextStatus = await invoke<DefaultImeStatus>("get_default_ime_status");
            if (!mountedRef.current || requestIdRef.current !== requestId || applyingRef.current) {
                return;
            }
            setStatus(nextStatus);
            setLoadError(null);
            setActionError(null);
        } catch (error) {
            if (!mountedRef.current || requestIdRef.current !== requestId || applyingRef.current) {
                return;
            }
            setStatus(null);
            setLoadError(String(error));
        } finally {
            if (mountedRef.current && requestIdRef.current === requestId) {
                setLoading(false);
            }
        }
    }, []);

    useEffect(() => {
        if (!enabled) return;
        mountedRef.current = true;
        void refreshStatus();
        const handleFocus = () => {
            if (!applyingRef.current) {
                void refreshStatus({ silent: true });
            }
        };
        window.addEventListener("focus", handleFocus);
        let disposed = false;
        let unlistenFocus: (() => void) | undefined;
        if (isTauri()) {
            void getCurrentWindow().onFocusChanged(({ payload: focused }) => {
                if (!disposed && focused) {
                    handleFocus();
                }
            }).then((stop) => {
                if (disposed) stop();
                else unlistenFocus = stop;
            }).catch(() => {});
        }
        return () => {
            disposed = true;
            mountedRef.current = false;
            window.removeEventListener("focus", handleFocus);
            unlistenFocus?.();
        };
    }, [enabled, refreshStatus]);

    const applyDefaultIme = useCallback(async () => {
        if (applyingRef.current) return;
        applyingRef.current = true;
        requestIdRef.current += 1;
        setApplying(true);
        setActionError(null);
        try {
            const result = await invoke<SetDefaultImeResponse>("set_default_ime");
            if (!mountedRef.current) return;
            setStatus(result.status);
            setLoadError(null);
            if (result.applied) {
                setActionError(null);
                toast("azooKey を既定の IME に設定しました");
            } else {
                const message = result.message ?? "既定の IME に設定できませんでした。";
                setActionError(message);
                toast("既定の IME に設定できませんでした", { description: message });
            }
        } catch (error) {
            if (!mountedRef.current) return;
            const message = String(error);
            // Windows state may have changed before a readback or IPC error occurred.
            // Discard the stale pre-mutation status and prompt a fresh status check.
            setStatus(null);
            setLoadError(null);
            setActionError(message);
            toast("既定の IME に設定できませんでした", { description: message });
        } finally {
            applyingRef.current = false;
            if (mountedRef.current) {
                setApplying(false);
                setLoading(false);
            }
        }
    }, []);

    const openWindowsSettings = useCallback(async () => {
        if (openingSettings) return;
        setOpeningSettings(true);
        try {
            await invoke("open_windows_keyboard_settings");
        } catch (error) {
            toast("Windows のキーボード設定を開けませんでした", { description: String(error) });
        } finally {
            if (mountedRef.current) {
                setOpeningSettings(false);
            }
        }
    }, [openingSettings]);

    const canSetDefault =
        !loading
        && !applying
        && !loadError
        && status !== null
        && status.state !== "default"
        && status.state !== "not_registered";

    const canRecheck = Boolean(loadError || status?.state === "unknown" || (!status && actionError));
    const alertMessage = actionError ?? loadError ?? status?.detail ?? null;
    const statusSummary = statusText(status, loading, loadError, actionError);

    return {
        status,
        loading,
        applying,
        openingSettings,
        loadError,
        actionError,
        canSetDefault,
        canRecheck,
        alertMessage,
        statusSummary,
        refreshStatus,
        applyDefaultIme,
        openWindowsSettings,
    };
}

export function DefaultImeBanner({ ime }: { ime: DefaultImeController }) {
    if (ime.status?.state !== "not_default") {
        return null;
    }

    return (
        <div
            data-testid="default-ime-banner"
            role="region"
            aria-label="既定の IME の案内"
            className="flex flex-wrap items-center justify-between gap-3 rounded-md border border-border bg-muted/45 px-4 py-2.5"
        >
            <div className="flex min-w-0 items-center gap-2 text-sm">
                <Info className="size-4 shrink-0 text-muted-foreground" aria-hidden="true" />
                <span className="truncate">azooKey は Windows の既定の IME に設定されていません</span>
            </div>
            <Button
                size="sm"
                variant="outline"
                disabled={!ime.canSetDefault}
                onClick={() => void ime.applyDefaultIme()}
            >
                {ime.applying ? "設定中…" : "既定に設定"}
            </Button>
        </div>
    );
}

export function DefaultImeSystemSection({ ime }: { ime: DefaultImeController }) {
    return (
        <SettingsSection title="システム">
            <SettingsRow label="Windows の既定の IME" description={ime.statusSummary}>
                <div data-default-ime-actions="" className="flex flex-wrap items-center justify-end gap-2">
                    {ime.status?.state === "default" && (
                        <span
                            role="status"
                            className="rounded-full border border-emerald-500/35 bg-emerald-500/10 px-2.5 py-0.5 text-xs font-medium text-emerald-700 dark:text-emerald-400"
                        >
                            設定済み
                        </span>
                    )}
                    {ime.canSetDefault && (
                        <Button
                            size="sm"
                            variant="outline"
                            disabled={!ime.canSetDefault}
                            onClick={() => void ime.applyDefaultIme()}
                        >
                            {ime.applying ? "設定中…" : "既定に設定"}
                        </Button>
                    )}
                    {ime.canRecheck && (
                        <Button
                            size="sm"
                            variant="outline"
                            disabled={ime.loading || ime.applying}
                            onClick={() => void ime.refreshStatus()}
                        >
                            再確認
                        </Button>
                    )}
                    <Button
                        size="sm"
                        variant={ime.status?.state === "default" ? "outline" : "ghost"}
                        disabled={ime.openingSettings}
                        onClick={() => void ime.openWindowsSettings()}
                    >
                        {ime.openingSettings ? "開いています…" : "Windows の設定"}
                    </Button>
                </div>
            </SettingsRow>
            {ime.alertMessage && (
                <div className="border-t-0! px-4 pb-3.5 pt-0">
                    <p className="text-xs text-destructive break-words" role="alert">
                        {ime.alertMessage}
                    </p>
                </div>
            )}
        </SettingsSection>
    );
}
