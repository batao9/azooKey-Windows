import React, { useRef } from "react";
import ReactDOM from "react-dom/client";
import { invoke, isTauri } from "@tauri-apps/api/core";
import { createBrowserRouter, Navigate, Outlet, RouterProvider, useLocation } from "react-router";
import "./index.css";
import { SidebarProvider, SidebarTrigger } from "@/components/ui/sidebar";
import { ThemeProvider } from "@/components/theme-provider";
import { AppSidebar, settingsPages } from "@/components/app-sidebar";
import { UpdateProvider } from "@/components/update-provider";
import { General } from "@/pages/general";
import { About } from "@/pages/about";
import { Dictionary } from "@/pages/dictionary";
import { Toaster } from "@/components/ui/sonner";
import { showConfigStartupNoticeOnce, showUpdateInstallResultOnce } from "@/lib/config";

function SettingsLayout() {
    const { pathname } = useLocation();
    const title = settingsPages.find((page) => page.url === pathname)?.title ?? "設定";
    // Remount the scroll region on navigation, not on edits or saves.
    const headerRef = useRef<HTMLHeadingElement>(null);
    React.useEffect(() => { headerRef.current?.focus({ preventScroll: true }); }, [pathname]);
    return (
        <ThemeProvider defaultTheme="system" storageKey="vite-ui-theme">
            <UpdateProvider>
                <SidebarProvider
                    className="h-dvh min-h-0 overflow-hidden"
                    style={{ "--sidebar-width": "14rem", "--sidebar-width-icon": "calc(3rem + 1px)" } as React.CSSProperties}
                >
                    <AppSidebar />
                    <main className="flex min-h-0 min-w-0 flex-1 flex-col bg-background">
                        <header className="flex h-14 shrink-0 items-center gap-3 border-b px-4 sm:px-6">
                            <SidebarTrigger aria-label="設定メニューを開閉" className="md:hidden" />
                            <h1 ref={headerRef} tabIndex={-1} className="text-lg font-semibold outline-none">{title}</h1>
                        </header>
                        <div key={pathname} className={`settings-page min-h-0 flex-1 p-4 sm:p-6 ${pathname === "/dictionary" ? "overflow-hidden" : "overflow-auto"}`}>
                            <Outlet />
                        </div>
                    </main>
                    <Toaster position="top-right" closeButton />
                </SidebarProvider>
            </UpdateProvider>
        </ThemeProvider>
    );
}

function createSettingsRouter() {
    return createBrowserRouter([{
        element: <SettingsLayout />,
        children: [
            { path: "/", element: <General key="general" page="general" /> },
            { path: "/input", element: <General key="input" page="input" /> },
            { path: "/conversion", element: <General key="conversion" page="conversion" /> },
            { path: "/keys", element: <General key="keys" page="keys" /> },
            { path: "/advanced", element: <General key="advanced" page="advanced" /> },
            { path: "/dictionary", element: <Dictionary /> },
            { path: "/about", element: <About /> },
            { path: "/zenzai", element: <Navigate to="/" replace /> },
            { path: "/debug", element: <Navigate to="/advanced" replace /> },
            { path: "*", element: <Navigate to="/" replace /> },
        ],
    }]);
}

async function bootstrap() {
    if (isTauri() && window.location.pathname === "/") {
        try {
            const initialRoute = await invoke<string | null>("get_initial_route");
            if (initialRoute === "/about") {
                window.history.replaceState(null, "", "/about");
            }
        } catch {
            // Keep default route if initial route query fails.
        }
    }

    const router = createSettingsRouter();
    ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
        <React.StrictMode><RouterProvider router={router} /></React.StrictMode>,
    );

    void showConfigStartupNoticeOnce();
    void showUpdateInstallResultOnce();
}

void bootstrap();
