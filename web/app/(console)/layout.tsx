"use client";

import Link from "next/link";
import { usePathname, useRouter } from "next/navigation";
import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";
import {
  BotIcon,
  FlaskConicalIcon,
  HistoryIcon,
  LayoutDashboardIcon,
  PuzzleIcon,
  ScrollTextIcon,
  Settings2Icon,
  ShieldCheckIcon,
  UserRoundIcon,
  UsersIcon,
} from "lucide-react";

import { ThemeToggle } from "@/components/theme-toggle";
import { useAppName } from "@/hooks/use-app-name";
import { ErrorAlert } from "@/components/ui";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { api, isUnauthorized, messageOf } from "@/lib/api";
import { MeProvider, isAdminOrOwner, isOwner } from "@/lib/me";
import { clearApiCache } from "@/lib/swr";
import { ROLE_LABELS, type Me } from "@/lib/types";

const NAV = [
  { href: "/dashboard", label: "概览", icon: LayoutDashboardIcon },
  { href: "/bots", label: "投递中心", icon: BotIcon },
  { href: "/debug", label: "推送调试", icon: FlaskConicalIcon },
  { href: "/logs", label: "投递记录", icon: ScrollTextIcon },
  { href: "/security", label: "安全设置", icon: ShieldCheckIcon },
  { href: "/account", label: "个人中心", icon: UserRoundIcon },
];

const ADMIN_NAV = [
  { href: "/plugins", label: "插件管理", icon: PuzzleIcon },
  { href: "/users", label: "用户管理", icon: UsersIcon },
  { href: "/audit", label: "审计日志", icon: HistoryIcon },
];

const OWNER_NAV = [
  { href: "/settings", label: "系统设置", icon: Settings2Icon },
];

function revealActiveNavItem(nav: HTMLElement | null) {
  if (!nav || nav.scrollWidth <= nav.clientWidth) return;
  const activeItem = nav.querySelector<HTMLElement>('[aria-current="page"]');
  if (!activeItem) return;

  const navRect = nav.getBoundingClientRect();
  const itemRect = activeItem.getBoundingClientRect();
  const overflowLeft = itemRect.left - navRect.left;
  const overflowRight = itemRect.right - navRect.right;

  if (overflowLeft < 0) {
    nav.scrollLeft += Math.floor(overflowLeft);
  } else if (overflowRight > 0) {
    nav.scrollLeft += Math.ceil(overflowRight);
  }
}

export default function ConsoleLayout({ children }: { children: ReactNode }) {
  const router = useRouter();
  const pathname = usePathname();
  const appName = useAppName();
  const navRef = useRef<HTMLElement>(null);
  const [me, setMe] = useState<Me | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [logoutError, setLogoutError] = useState<string | null>(null);
  const [loggingOut, setLoggingOut] = useState(false);
  const navRole = me?.role;

  const load = useCallback(async () => {
    setError(null);
    try {
      setMe(await api<Me>("/api/auth/me"));
    } catch (err) {
      if (isUnauthorized(err)) {
        // 会话失效与登出走同一清理路径，避免共享浏览器残留上一账号数据。
        await clearApiCache();
        router.replace("/login");
        return;
      }
      setError(messageOf(err));
    }
  }, [router]);

  useEffect(() => {
    void load();
  }, [load]);

  useEffect(() => {
    if (!navRole) return;
    revealActiveNavItem(navRef.current);
  }, [navRole, pathname]);

  useEffect(() => {
    if (!navRole) return;
    const nav = navRef.current;
    if (!nav) return;

    let lastWidth = nav.clientWidth;
    const observer = new ResizeObserver(() => {
      const width = nav.clientWidth;
      if (width === lastWidth) return;
      lastWidth = width;
      revealActiveNavItem(nav);
    });
    observer.observe(nav);
    return () => observer.disconnect();
  }, [navRole]);

  async function logout() {
    setLogoutError(null);
    setLoggingOut(true);
    try {
      await api("/api/auth/logout", { method: "POST" });
    } catch (err) {
      // 会话已失效等价于登出成功；其它失败必须提示，不能静默跳转。
      if (!isUnauthorized(err)) {
        setLogoutError(`退出登录失败：${messageOf(err)}`);
        setLoggingOut(false);
        // 失败也清一次缓存，避免共享浏览器残留上一账号的列表数据。
        await clearApiCache();
        return;
      }
    }
    await clearApiCache();
    router.replace("/login");
  }

  if (!me) {
    return (
      <main className="flex min-h-screen items-center justify-center px-4">
        <div className="text-center">
          {error ? (
            <>
              <p className="text-sm text-destructive">{error}</p>
              <Button className="mt-4" variant="secondary" onClick={() => void load()}>
                重试
              </Button>
            </>
          ) : (
            <p className="text-sm text-muted-foreground">正在校验登录状态…</p>
          )}
        </div>
      </main>
    );
  }

  return (
    <MeProvider me={me} refresh={load}>
      <div className="flex min-h-screen flex-col lg:h-dvh lg:min-h-0 lg:flex-row lg:overflow-hidden">
        <aside className="flex shrink-0 flex-col gap-4 border-b bg-sidebar px-4 py-4 text-sidebar-foreground lg:h-full lg:w-60 lg:overflow-y-auto lg:border-r lg:border-b-0 lg:px-3 lg:py-6">
          <div className="flex items-start justify-between gap-2 px-2">
            <div className="min-w-0">
              <p
                className="font-heading text-base leading-snug font-medium tracking-tight break-words"
                title={appName}
              >
                {appName}
              </p>
              <div className="mt-2 flex items-center gap-2">
                <span className="truncate text-sm text-muted-foreground">{me.email}</span>
                <Badge variant="secondary">{ROLE_LABELS[me.role]}</Badge>
              </div>
            </div>
            <div className="flex shrink-0 items-center gap-1">
              <ThemeToggle className="-mt-1 -mr-1 shrink-0" />
              {/* 侧栏底部的退出按钮只在 lg 以上存在，窄屏必须另有入口 */}
              <Button
                className="-mt-1 lg:hidden"
                disabled={loggingOut}
                size="sm"
                variant="ghost"
                onClick={() => void logout()}
              >
                {loggingOut ? "退出中…" : "退出"}
              </Button>
            </div>
          </div>

          <nav
            ref={navRef}
            className="flex gap-1 overflow-x-auto lg:flex-col lg:overflow-visible"
          >
            {(isAdminOrOwner(me.role)
              ? [...NAV, ...ADMIN_NAV, ...(isOwner(me.role) ? OWNER_NAV : [])]
              : NAV
            ).map((item) => {
              const active = pathname === item.href || pathname.startsWith(`${item.href}/`);
              const Icon = item.icon;
              return (
                <Link
                  aria-current={active ? "page" : undefined}
                  key={item.href}
                  className={[
                    "flex shrink-0 items-center gap-2.5 rounded-2xl px-3 py-2 text-sm font-medium transition-colors",
                    active
                      ? "bg-sidebar-accent text-sidebar-accent-foreground"
                      : "text-muted-foreground hover:bg-sidebar-accent/60 hover:text-sidebar-foreground",
                  ].join(" ")}
                  href={item.href}
                >
                  <Icon className="size-4" />
                  {item.label}
                </Link>
              );
            })}
          </nav>

          <div className="mt-auto hidden flex-col gap-3 border-t pt-4 lg:flex">
            <div className="px-2">
              <p className="truncate text-sm font-medium">{me.name || me.email}</p>
              <p className="truncate text-sm text-muted-foreground">{me.email}</p>
            </div>
            <Button disabled={loggingOut} variant="outline" onClick={() => void logout()}>
              {loggingOut ? "退出中…" : "退出登录"}
            </Button>
          </div>
        </aside>

        <main className="min-w-0 flex-1 px-4 py-6 lg:overflow-y-auto lg:px-8 lg:py-8">
          <div className="mx-auto w-full max-w-[1400px]">
            {/* load() 刷新失败（含刷新 me）也必须提示，否则只剩一个空白控制台 */}
            <ErrorAlert message={logoutError ?? error} />
            {children}
          </div>
        </main>
      </div>
    </MeProvider>
  );
}
