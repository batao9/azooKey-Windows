import { invoke } from "@tauri-apps/api/core";
import { toast } from "sonner";
import { createSerialTaskQueue } from "@/lib/config-save-controller.js";
import type { AppConfig } from "@/lib/config-schema";

type ConfigStartupNotice = {
    kind: string;
    message: string;
    backup_path?: string | null;
};

type UpdateConfigResponse = {
    saved: boolean;
    server_applied: boolean;
    changed: boolean;
    config: AppConfig;
    message?: string | null;
};

type ZenzaiSettings = {
    zenzai: AppConfig["zenzai"];
    backend_restart_pending: boolean;
};

type UpdateInstallResult = {
    status: string;
    exit_code?: number | null;
    needs_restart: boolean;
    message: string;
    completed_at: string;
    installer_path?: string | null;
    install_log_path?: string | null;
};

const SERVER_APPLY_WARNING =
    "設定を保存しましたが、IME への反映に失敗しました。再起動後に反映されます。";
const enqueueConfigUpdate = createSerialTaskQueue();

export const getConfigAfterPendingUpdates = async (): Promise<AppConfig> =>
    enqueueConfigUpdate(() => invoke<AppConfig>("get_config"));

export const getZenzaiSettingsAfterPendingUpdates = (): Promise<ZenzaiSettings> =>
    enqueueConfigUpdate(() => invoke<ZenzaiSettings>("get_zenzai_settings"));

export const restartConversionServer = (
    zenzaiBackend?: string,
    zenzaiModel?: string,
): Promise<boolean> =>
    enqueueConfigUpdate(() =>
        invoke<boolean>("restart_server", { zenzaiBackend, zenzaiModel }),
    );

export const showConfigStartupNoticeOnce = async () => {
    try {
        const notice = await invoke<ConfigStartupNotice | null>(
            "take_config_startup_notice",
        );
        if (!notice) {
            return;
        }

        toast(notice.message, {
            description: notice.backup_path
                ? `退避先: ${notice.backup_path}`
                : undefined,
            duration: 10000,
        });
    } catch (_error) {
        // Startup notice is best effort; normal settings loading still handles errors.
    }
};

export const showUpdateInstallResultOnce = async () => {
    try {
        const result = await invoke<UpdateInstallResult | null>(
            "take_update_install_result",
        );
        if (!result) {
            return;
        }

        toast(result.message, {
            description: result.needs_restart
                ? "再起動後に新しいバージョンが有効になります"
                : result.status === "failed"
                  ? result.install_log_path
                      ? `ログ: ${result.install_log_path}`
                      : undefined
                  : undefined,
            duration: result.status === "failed" || result.needs_restart ? 12000 : 6000,
        });
    } catch (_error) {
        // Update result notification is best effort.
    }
};

export const saveConfigWithToast = async (
    updater: (config: AppConfig) => void,
    failureMessage = "設定の更新に失敗しました",
): Promise<AppConfig | null> =>
    enqueueConfigUpdate(async () => {
        try {
            const baseConfig = await invoke<AppConfig>("get_config");
            const data = structuredClone(baseConfig);
            updater(data);
            const result = await invoke<UpdateConfigResponse>("update_config", {
                baseConfig,
                newConfig: data,
            });

            if (result.saved && !result.server_applied) {
                toast(SERVER_APPLY_WARNING, {
                    description: result.message ?? undefined,
                    duration: 10000,
                });
            }

            return result.config;
        } catch (_error) {
            toast(failureMessage);
            return null;
        }
    });
