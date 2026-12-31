import { useCallback, useEffect, useRef, useState } from "react";
import { invoke, isTauri } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { toast } from "sonner";

import { Button } from "@/components/ui/button";
import { SettingsSection } from "@/components/settings-section";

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
            return "azooKey が既定の IME に設定されています。";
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

export function DefaultImeSection() {
    const [status, setStatus] = useState<DefaultImeStatus | null>(null);
    const [loading, setLoading] = useState(true);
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
    }, [refreshStatus]);

    const applyDefaultIme = async () => {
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
    };

    const openWindowsSettings = async () => {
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
    };

    const canSetDefault =
        !loading
        && !applying
        && !loadError
        && status !== null
        && status.state !== "default"
        && status.state !== "not_registered";

    const canRecheck = Boolean(loadError || status?.state === "unknown" || (!status && actionError));

    const alertMessage = actionError ?? loadError ?? status?.detail ?? null;

    return (
        <SettingsSection title="Windows の既定の IME">
            <div className="space-y-3 p-4">
                <p className="text-sm font-medium" role="status">
                    {statusText(status, loading, loadError, actionError)}
                </p>
                <p className="settings-description">
                    別の IME に戻す場合や、アプリごとに異なる入力方式を使う設定は、Windows の「入力」設定内の「キーボードの詳細設定」から変更できます。
                </p>
                {alertMessage && (
                    <p className="text-xs text-destructive break-words" role="alert">
                        {alertMessage}
                    </p>
                )}
                <div className="flex flex-wrap items-center gap-2">
                    <Button disabled={!canSetDefault} onClick={() => void applyDefaultIme()}>
                        {applying
                            ? "設定中…"
                            : status?.state === "default"
                                ? "設定済み"
                                : "既定の IME に設定"}
                    </Button>
                    {canRecheck && (
                        <Button
                            variant="outline"
                            disabled={loading || applying}
                            onClick={() => void refreshStatus()}
                        >
                            再確認
                        </Button>
                    )}
                    <Button
                        variant="outline"
                        disabled={openingSettings}
                        onClick={() => void openWindowsSettings()}
                    >
                        {openingSettings ? "開いています…" : "Windows の設定を開く"}
                    </Button>
                </div>
            </div>
        </SettingsSection>
    );
}
