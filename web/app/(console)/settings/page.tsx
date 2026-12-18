"use client";

import { useEffect, useMemo, useState } from "react";
import {
  CircleCheckIcon,
  LockIcon,
  RotateCcwIcon,
  SearchIcon,
  TriangleAlertIcon,
  XIcon,
} from "lucide-react";

import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/components/ui/alert-dialog";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  Card,
  CardAction,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card";
import {
  Field,
  FieldContent,
  FieldDescription,
  FieldError,
  FieldGroup,
  FieldLabel,
  FieldTitle,
} from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import {
  Select,
  SelectContent,
  SelectGroup,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { Separator } from "@/components/ui/separator";
import { Switch } from "@/components/ui/switch";
import { StepUpDialog } from "@/components/security/step-up-dialog";
import { EmptyHint, ErrorAlert, PageHeader } from "@/components/ui";
import { PageState } from "@/components/page-state";
import { useStepUp } from "@/hooks/use-step-up";
import { api, messageOf } from "@/lib/api";
import { useApi } from "@/lib/hooks";
import { isSuperAdmin, useMe } from "@/lib/me";
import {
  DEFAULT_CATEGORY,
  SETTINGS_CATEGORIES,
  buildCategoryPatch,
  buildDraft,
  canRestoreDefault,
  categoryBySlug,
  categoryHasChanges,
  categoryFromHash,
  defaultDraftValue,
  deploymentRows,
  groupItemsBySection,
  isDraftAtDefault,
  itemBadgeState,
  resetCategoryDraft,
  resolvePanel,
  searchSettings,
  validateDirtyItems,
  type CategorySlug,
  type DraftMap,
  type DraftValue,
  type SettingSearchResult,
} from "@/lib/system-settings";
import type { SettingGroup, SettingItem, SystemSettings } from "@/lib/types";

const TIMEZONE_SUGGESTIONS = [
  "Asia/Shanghai",
  "Asia/Hong_Kong",
  "Asia/Singapore",
  "Asia/Tokyo",
  "UTC",
  "Europe/London",
  "Europe/Berlin",
  "America/New_York",
  "America/Los_Angeles",
];

interface PendingSwitch {
  slug: CategorySlug;
  clearSearch: boolean;
  highlightKey: string | null;
  fromHash: boolean;
}

function SettingBadges({
  item,
  value,
}: {
  item: SettingItem;
  value: DraftValue | undefined;
}) {
  const badge = itemBadgeState(item, value);
  if (!badge.environment && !badge.customized && !badge.unsaved) return null;
  return (
    <span className="flex flex-wrap items-center gap-1.5">
      {badge.environment ? (
        <Badge variant="outline">来自环境变量</Badge>
      ) : null}
      {badge.customized ? <Badge variant="secondary">已自定义</Badge> : null}
      {badge.unsaved ? (
        <Badge
          className="border-amber-500/40 bg-amber-500/10 text-amber-700 dark:text-amber-400"
          variant="outline"
        >
          未保存
        </Badge>
      ) : null}
    </span>
  );
}

function RestoreDefaultButton({
  disabled,
  onClick,
}: {
  disabled: boolean;
  onClick: () => void;
}) {
  return (
    <Button
      disabled={disabled}
      size="xs"
      title="将草稿恢复为默认值，仍需点击保存"
      type="button"
      variant="ghost"
      onClick={onClick}
    >
      <RotateCcwIcon />
      恢复默认
    </Button>
  );
}

function CategoryNav({
  active,
  dirtySlugs,
  onSelect,
  orientation,
}: {
  active: CategorySlug;
  dirtySlugs: ReadonlySet<CategorySlug>;
  onSelect: (slug: CategorySlug) => void;
  orientation: "vertical" | "horizontal";
}) {
  const vertical = orientation === "vertical";
  return (
    <nav
      aria-label="系统设置分类"
      className={
        vertical
          ? "flex flex-col gap-1"
          : "flex gap-2 overflow-x-auto pb-1"
      }
    >
      {SETTINGS_CATEGORIES.map((category) => {
        const isActive = category.slug === active;
        const dirty = dirtySlugs.has(category.slug);
        return (
          <button
            key={category.slug}
            aria-current={isActive ? "page" : undefined}
            className={[
              "flex items-center gap-2 rounded-2xl px-3 py-2 text-sm font-medium transition-colors",
              vertical ? "w-full text-left" : "shrink-0 whitespace-nowrap",
              isActive
                ? "bg-accent text-accent-foreground"
                : "text-muted-foreground hover:bg-muted hover:text-foreground",
            ].join(" ")}
            type="button"
            onClick={() => onSelect(category.slug)}
          >
            <span className="truncate">{category.name}</span>
            {category.readOnly ? (
              <LockIcon
                aria-label="只读"
                className="size-3.5 shrink-0 opacity-60"
              />
            ) : null}
            {dirty ? (
              <span
                aria-label="有未保存修改"
                className={[
                  "size-1.5 shrink-0 rounded-full bg-amber-500",
                  vertical ? "ml-auto" : "",
                ].join(" ")}
                role="img"
              />
            ) : null}
          </button>
        );
      })}
    </nav>
  );
}

export default function SettingsPage() {
  const me = useMe();
  const superAdmin = isSuperAdmin(me.role);
  const settings = useApi<SystemSettings>(
    superAdmin ? "/api/admin/settings" : null,
  );
  const stepUp = useStepUp();

  const [activeCategory, setActiveCategory] =
    useState<CategorySlug>(DEFAULT_CATEGORY);
  const [draft, setDraft] = useState<DraftMap>({});
  const [query, setQuery] = useState("");
  const [saving, setSaving] = useState(false);
  const [showErrors, setShowErrors] = useState(false);
  const [serverError, setServerError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [highlightKey, setHighlightKey] = useState<string | null>(null);
  const [pendingSwitch, setPendingSwitch] = useState<PendingSwitch | null>(
    null,
  );

  useEffect(() => {
    const data = settings.data;
    if (!data) return;
    setDraft(buildDraft(data.groups));
  }, [settings.data]);

  useEffect(() => {
    const slug = categoryFromHash(window.location.hash);
    if (slug) setActiveCategory(slug);
  }, []);

  const category = categoryBySlug(activeCategory);
  const currentGroup = useMemo<SettingGroup | undefined>(() => {
    const groups = settings.data?.groups ?? [];
    return groups.find((group) => group.name === category.name);
  }, [settings.data, category.name]);

  const dirtySlugs = useMemo(() => {
    const dirty = new Set<CategorySlug>();
    if (!settings.data) return dirty;
    for (const item of SETTINGS_CATEGORIES) {
      if (item.readOnly) continue;
      const group = settings.data.groups.find(
        (candidate) => candidate.name === item.name,
      );
      if (group && categoryHasChanges(group, draft)) dirty.add(item.slug);
    }
    return dirty;
  }, [settings.data, draft]);

  const currentDirty = currentGroup
    ? categoryHasChanges(currentGroup, draft)
    : false;

  const localErrors = useMemo(() => {
    if (!showErrors || !currentGroup) return {} as Record<string, string>;
    return validateDirtyItems(currentGroup.items, draft);
  }, [showErrors, currentGroup, draft]);

  const panel = resolvePanel(activeCategory, query);
  const searchQuery = panel.mode === "search" ? panel.query : "";
  const searchResults = useMemo(() => {
    if (!settings.data || !searchQuery) return [];
    return searchSettings(settings.data.groups, searchQuery);
  }, [settings.data, searchQuery]);

  const timezoneItems = useMemo(() => {
    const supported = (
      Intl as { supportedValuesOf?: (key: string) => string[] }
    ).supportedValuesOf?.("timeZone");
    const extras = Array.from(
      new Set([...(supported ?? []), ...TIMEZONE_SUGGESTIONS]),
    )
      .filter((zone) => !TIMEZONE_SUGGESTIONS.includes(zone))
      .sort();
    const names = [...TIMEZONE_SUGGESTIONS, ...extras];
    const current = String(draft.timezone ?? "").trim();
    if (current && !names.includes(current)) names.unshift(current);
    return [
      { value: "", label: "跟随容器 TZ" },
      ...names.map((zone) => ({ value: zone, label: zone })),
    ];
  }, [draft.timezone]);

  function writeHash(slug: CategorySlug) {
    const nextHash = `#${slug}`;
    if (window.location.hash === nextHash) return;
    window.history.replaceState(
      null,
      "",
      `${window.location.pathname}${window.location.search}${nextHash}`,
    );
  }

  function clearTransientState() {
    setShowErrors(false);
    setServerError(null);
    setNotice(null);
  }

  function applySwitch(
    slug: CategorySlug,
    options: {
      clearSearch?: boolean;
      highlightKey?: string | null;
      writeHash?: boolean;
    } = {},
  ) {
    if (slug !== activeCategory && currentGroup) {
      setDraft((previous) => resetCategoryDraft(previous, currentGroup));
    }
    setActiveCategory(slug);
    if (options.clearSearch) setQuery("");
    if (options.writeHash !== false) writeHash(slug);
    clearTransientState();
    setHighlightKey(options.highlightKey ?? null);
  }

  function requestSwitch(
    slug: CategorySlug,
    options: { clearSearch?: boolean; highlightKey?: string | null } = {},
  ) {
    if (slug === activeCategory) {
      if (options.clearSearch) setQuery("");
      if (options.highlightKey) setHighlightKey(options.highlightKey);
      return;
    }
    if (currentDirty) {
      setPendingSwitch({
        slug,
        clearSearch: options.clearSearch ?? true,
        highlightKey: options.highlightKey ?? null,
        fromHash: false,
      });
      return;
    }
    applySwitch(slug, {
      clearSearch: options.clearSearch ?? true,
      highlightKey: options.highlightKey ?? null,
    });
  }

  function openSearchResult(result: SettingSearchResult) {
    if (result.slug === activeCategory) {
      setQuery("");
      setHighlightKey(result.item.key);
      return;
    }
    requestSwitch(result.slug, {
      clearSearch: true,
      highlightKey: result.item.key,
    });
  }

  function cancelPendingSwitch() {
    if (pendingSwitch?.fromHash) {
      window.history.replaceState(
        null,
        "",
        `${window.location.pathname}${window.location.search}#${activeCategory}`,
      );
    }
    setPendingSwitch(null);
  }

  function confirmPendingSwitch() {
    const pending = pendingSwitch;
    if (!pending) return;
    setPendingSwitch(null);
    applySwitch(pending.slug, {
      clearSearch: pending.clearSearch,
      highlightKey: pending.highlightKey,
      writeHash: !pending.fromHash,
    });
  }

  useEffect(() => {
    function handleHashChange() {
      const slug = categoryFromHash(window.location.hash);
      if (!slug || slug === activeCategory || pendingSwitch) return;
      if (currentDirty) {
        setPendingSwitch({
          slug,
          clearSearch: true,
          highlightKey: null,
          fromHash: true,
        });
        return;
      }
      applySwitch(slug, { clearSearch: true, writeHash: false });
    }
    window.addEventListener("hashchange", handleHashChange);
    return () => window.removeEventListener("hashchange", handleHashChange);
  });

  useEffect(() => {
    if (!currentDirty) return;
    function handleBeforeUnload(event: BeforeUnloadEvent) {
      event.preventDefault();
      event.returnValue = "";
    }
    window.addEventListener("beforeunload", handleBeforeUnload);
    return () => window.removeEventListener("beforeunload", handleBeforeUnload);
  }, [currentDirty]);

  useEffect(() => {
    if (!highlightKey || panel.mode !== "category") return;
    const scrollTimer = window.setTimeout(() => {
      document
        .getElementById(`setting-row-${highlightKey}`)
        ?.scrollIntoView({ behavior: "smooth", block: "center" });
    }, 60);
    const clearTimer = window.setTimeout(() => {
      setHighlightKey(null);
    }, 2400);
    return () => {
      window.clearTimeout(scrollTimer);
      window.clearTimeout(clearTimer);
    };
  }, [highlightKey, panel.mode, activeCategory]);

  if (!superAdmin) {
    return (
      <div>
        <PageHeader
          title="系统设置"
          description="非敏感运行配置保存在数据库中，保存后立即生效，无需重启容器"
        />
        <EmptyHint>仅超级管理员可访问。</EmptyHint>
      </div>
    );
  }

  function updateValue(item: SettingItem, value: DraftValue) {
    setDraft((previous) => ({ ...previous, [item.key]: value }));
    setNotice(null);
  }

  function restoreDefault(item: SettingItem) {
    updateValue(item, defaultDraftValue(item));
  }

  async function saveCurrentCategory() {
    if (!currentGroup || saving) return;
    const errors = validateDirtyItems(currentGroup.items, draft);
    setShowErrors(true);
    setNotice(null);
    if (Object.keys(errors).length > 0) {
      setServerError(null);
      const firstKey = currentGroup.items.find(
        (item) => errors[item.key],
      )?.key;
      if (firstKey) {
        window.requestAnimationFrame(() => {
          const element = document.getElementById(`setting-${firstKey}`);
          element?.scrollIntoView({ behavior: "smooth", block: "center" });
          if (element instanceof HTMLElement) element.focus();
        });
      }
      return;
    }
    const patch = buildCategoryPatch(currentGroup, draft);
    if (Object.keys(patch).length === 0) return;
    setSaving(true);
    setServerError(null);
    try {
      const data = await stepUp.withStepUp(() =>
        api<SystemSettings>("/api/admin/settings", {
          method: "PATCH",
          body: patch,
        }),
      );
      settings.setData(data);
      setDraft(buildDraft(data.groups));
      setShowErrors(false);
      setNotice("设置已保存并立即生效");
    } catch (err) {
      setServerError(messageOf(err));
    } finally {
      setSaving(false);
    }
  }

  function renderSettingItem(item: SettingItem) {
    const value = draft[item.key];
    const error = localErrors[item.key];
    const highlighted = highlightKey === item.key;
    const id = `setting-${item.key}`;
    const descriptionId = `${id}-description`;
    const errorId = error ? `${id}-error` : undefined;
    const describedBy =
      [descriptionId, errorId].filter(Boolean).join(" ") || undefined;
    const wrapperClass = [
      "-mx-3 scroll-mt-28 rounded-2xl px-3 py-2 transition-colors",
      highlighted ? "bg-primary/5 ring-2 ring-primary/40" : "",
    ].join(" ");
    const badges = <SettingBadges item={item} value={value} />;
    const restore = canRestoreDefault(item) ? (
      <RestoreDefaultButton
        disabled={isDraftAtDefault(item, value)}
        onClick={() => restoreDefault(item)}
      />
    ) : null;

    if (item.kind === "bool") {
      return (
        <div
          key={item.key}
          className={wrapperClass}
          id={`setting-row-${item.key}`}
        >
          <Field
            className="rounded-2xl border bg-muted/20 p-3"
            data-invalid={error ? true : undefined}
            orientation="horizontal"
          >
            <FieldContent>
              <div className="flex flex-wrap items-center gap-2">
                <FieldTitle id={`${id}-label`}>{item.label}</FieldTitle>
                {badges}
              </div>
              <FieldDescription className="text-sm" id={descriptionId}>
                {item.description}
              </FieldDescription>
              <FieldError id={errorId}>{error}</FieldError>
            </FieldContent>
            <div className="flex shrink-0 items-center gap-1">
              {restore}
              <Switch
                aria-describedby={describedBy}
                aria-invalid={error ? true : undefined}
                aria-labelledby={`${id}-label`}
                checked={Boolean(value)}
                id={id}
                onCheckedChange={(checked) => updateValue(item, checked)}
              />
            </div>
          </Field>
        </div>
      );
    }

    if (item.key === "timezone" || item.kind === "select") {
      const options =
        item.key === "timezone"
          ? timezoneItems
          : item.options.map((option) => ({ value: option, label: option }));
      return (
        <div
          key={item.key}
          className={wrapperClass}
          id={`setting-row-${item.key}`}
        >
          <Field className="gap-2" data-invalid={error ? true : undefined}>
            <div className="flex flex-wrap items-start justify-between gap-2">
              <div className="flex flex-wrap items-center gap-2">
                <FieldLabel htmlFor={id}>{item.label}</FieldLabel>
                {badges}
              </div>
              {restore}
            </div>
            <Select
              items={options}
              value={String(value ?? "")}
              onValueChange={(next) => {
                if (next != null) updateValue(item, next);
              }}
            >
              <SelectTrigger
                aria-describedby={describedBy}
                aria-invalid={error ? true : undefined}
                className="w-full sm:max-w-md"
                id={id}
              >
                <SelectValue placeholder={item.label} />
              </SelectTrigger>
              <SelectContent alignItemWithTrigger={false}>
                <SelectGroup>
                  {options.map((option) => (
                    <SelectItem
                      key={option.value || "__empty__"}
                      value={option.value}
                    >
                      {option.label}
                    </SelectItem>
                  ))}
                </SelectGroup>
              </SelectContent>
            </Select>
            <FieldDescription className="text-sm" id={descriptionId}>
              {item.description}
            </FieldDescription>
            <FieldError id={errorId}>{error}</FieldError>
          </Field>
        </div>
      );
    }

    return (
      <div
        key={item.key}
        className={wrapperClass}
        id={`setting-row-${item.key}`}
      >
        <Field className="gap-2" data-invalid={error ? true : undefined}>
          <div className="flex flex-wrap items-start justify-between gap-2">
            <div className="flex flex-wrap items-center gap-2">
              <FieldLabel htmlFor={id}>{item.label}</FieldLabel>
              {badges}
            </div>
            {restore}
          </div>
          <Input
            aria-describedby={describedBy}
            aria-invalid={error ? true : undefined}
            autoComplete={item.secret ? "new-password" : "off"}
            id={id}
            max={item.maximum ?? undefined}
            min={item.minimum ?? undefined}
            placeholder={
              item.secret
                ? item.has_value
                  ? "已设置，留空保持不变"
                  : "未设置"
                : undefined
            }
            step={
              item.kind === "float"
                ? "any"
                : item.kind === "int"
                  ? "1"
                  : undefined
            }
            type={
              item.secret
                ? "password"
                : item.kind === "float" || item.kind === "int"
                  ? "number"
                  : item.key === "public_base_url"
                    ? "url"
                    : "text"
            }
            value={String(value ?? "")}
            onChange={(event) => updateValue(item, event.target.value)}
          />
          <FieldDescription className="text-sm" id={descriptionId}>
            {item.description}
          </FieldDescription>
          <FieldError id={errorId}>{error}</FieldError>
        </Field>
      </div>
    );
  }

  const deployment = settings.data?.deployment;

  return (
    <div>
      <PageHeader
        title="系统设置"
        description="按分类维护非敏感运行配置，保存后立即生效；敏感项留空表示不修改"
        action={
          <div className="relative w-full sm:w-80">
            <SearchIcon
              aria-hidden
              className="pointer-events-none absolute top-1/2 left-3 size-4 -translate-y-1/2 text-muted-foreground"
            />
            <Input
              aria-label="跨分类搜索设置项"
              className="pr-9 pl-9"
              placeholder="跨分类搜索名称、key 或说明"
              value={query}
              onChange={(event) => setQuery(event.target.value)}
            />
            {query ? (
              <Button
                aria-label="清空搜索"
                className="absolute top-1/2 right-1.5 -translate-y-1/2"
                size="icon-xs"
                type="button"
                variant="ghost"
                onClick={() => setQuery("")}
              >
                <XIcon />
              </Button>
            ) : null}
          </div>
        }
      />
      <ErrorAlert message={settings.error} />

      <PageState
        empty={!settings.data}
        emptyText="暂无设置数据"
        loading={settings.loading}
        loadingText="正在读取系统设置…"
      >
        {settings.data ? (
          <div className="grid gap-4 lg:grid-cols-[15rem_minmax(0,1fr)] lg:gap-6">
            <aside className="min-w-0">
              <div className="lg:hidden">
                <CategoryNav
                  active={activeCategory}
                  dirtySlugs={dirtySlugs}
                  orientation="horizontal"
                  onSelect={(slug) => requestSwitch(slug, { clearSearch: true })}
                />
              </div>
              <div className="hidden lg:sticky lg:top-0 lg:block lg:self-start">
                <p className="mb-2 px-3 text-xs font-medium tracking-wide text-muted-foreground">
                  设置分类
                </p>
                <CategoryNav
                  active={activeCategory}
                  dirtySlugs={dirtySlugs}
                  orientation="vertical"
                  onSelect={(slug) => requestSwitch(slug, { clearSearch: true })}
                />
              </div>
            </aside>

            <div className="min-w-0">
              {panel.mode === "search" ? (
                <Card size="sm">
                  <CardHeader>
                    <CardTitle>搜索结果</CardTitle>
                    <CardDescription>
                      匹配「{panel.query}」的设置项共 {searchResults.length} 项，点击结果跳转到所属分类
                    </CardDescription>
                  </CardHeader>
                  <CardContent>
                    {searchResults.length === 0 ? (
                      <EmptyHint>未找到匹配的设置项</EmptyHint>
                    ) : (
                      <div className="flex flex-col gap-1">
                        {searchResults.map((result) => (
                          <button
                            key={`${result.slug}-${result.item.key}`}
                            className="flex w-full flex-col gap-1 rounded-2xl px-3 py-3 text-left transition-colors hover:bg-muted/60 focus-visible:ring-3 focus-visible:ring-ring/30 focus-visible:outline-none"
                            type="button"
                            onClick={() => openSearchResult(result)}
                          >
                            <span className="flex flex-wrap items-center gap-2">
                              <span className="font-medium">
                                {result.item.label}
                              </span>
                              <Badge variant="outline">
                                {result.categoryName}
                              </Badge>
                              <span className="font-mono text-xs text-muted-foreground">
                                {result.item.key}
                              </span>
                            </span>
                            <span className="text-sm text-muted-foreground">
                              {result.item.description}
                            </span>
                          </button>
                        ))}
                      </div>
                    )}
                  </CardContent>
                </Card>
              ) : category.readOnly ? (
                <Card size="sm">
                  <CardHeader>
                    <CardTitle>{category.name}</CardTitle>
                    <CardDescription>{category.description}</CardDescription>
                  </CardHeader>
                  <CardContent>
                    {deployment ? (
                      <>
                        <dl className="divide-y rounded-2xl border">
                          {deploymentRows(deployment).map((row) => (
                            <div
                              key={row.label}
                              className="grid gap-1 px-4 py-3 sm:grid-cols-[minmax(0,14rem)_minmax(0,1fr)] sm:gap-4"
                            >
                              <dt className="text-sm text-muted-foreground">
                                {row.label}
                              </dt>
                              <dd className="min-w-0 text-sm font-medium break-words">
                                {row.tags && row.tags.length > 0 ? (
                                  <span className="flex flex-wrap gap-1.5">
                                    {row.tags.map((tag) => (
                                      <Badge
                                        key={tag}
                                        className="font-mono"
                                        variant="secondary"
                                      >
                                        {tag}
                                      </Badge>
                                    ))}
                                  </span>
                                ) : (
                                  row.value
                                )}
                              </dd>
                            </div>
                          ))}
                        </dl>
                        <Alert className="mt-4">
                          <AlertTitle>由环境变量提供的启动与敏感配置</AlertTitle>
                          <AlertDescription>
                            数据库连接、加密主密钥、初始管理员账号与运行拓扑在启动前读取，不在本页修改；投递账号凭据请到「投递中心」维护。可编辑分类中的敏感项保存后加密入库，不会回显明文。
                          </AlertDescription>
                        </Alert>
                      </>
                    ) : (
                      <EmptyHint>暂无启动与部署信息</EmptyHint>
                    )}
                  </CardContent>
                </Card>
              ) : currentGroup ? (
                <Card size="sm">
                  <CardHeader>
                    <CardTitle>{category.name}</CardTitle>
                    <CardDescription>{category.description}</CardDescription>
                    <CardAction>
                      <Button
                        disabled={!currentDirty || saving}
                        type="button"
                        onClick={() => void saveCurrentCategory()}
                      >
                        {saving ? "保存中…" : "保存修改"}
                      </Button>
                    </CardAction>
                  </CardHeader>
                  <CardContent className="flex flex-col gap-5">
                    {serverError ? (
                      <Alert variant="destructive">
                        <TriangleAlertIcon />
                        <AlertTitle>保存失败</AlertTitle>
                        <AlertDescription>{serverError}</AlertDescription>
                      </Alert>
                    ) : null}
                    {notice ? (
                      <Alert>
                        <CircleCheckIcon className="text-emerald-600 dark:text-emerald-500" />
                        <AlertTitle>已保存</AlertTitle>
                        <AlertDescription>{notice}</AlertDescription>
                      </Alert>
                    ) : null}
                    {groupItemsBySection(currentGroup.items).map(
                      (section, index) => (
                        <div
                          key={section.title || "default"}
                          className="flex flex-col gap-4"
                        >
                          {index > 0 ? <Separator className="mb-1" /> : null}
                          {section.title ? (
                            <h3 className="font-heading text-base font-medium">
                              {section.title}
                            </h3>
                          ) : null}
                          <FieldGroup className="gap-5">
                            {section.items.map((item) =>
                              renderSettingItem(item),
                            )}
                          </FieldGroup>
                        </div>
                      ),
                    )}
                  </CardContent>
                </Card>
              ) : (
                <Card size="sm">
                  <CardHeader>
                    <CardTitle>{category.name}</CardTitle>
                    <CardDescription>{category.description}</CardDescription>
                  </CardHeader>
                  <CardContent>
                    <EmptyHint>当前分类暂无设置项</EmptyHint>
                  </CardContent>
                </Card>
              )}
            </div>
          </div>
        ) : null}
      </PageState>

      <AlertDialog
        open={pendingSwitch !== null}
        onOpenChange={(open) => {
          if (!open) cancelPendingSwitch();
        }}
      >
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>有未保存的修改</AlertDialogTitle>
            <AlertDialogDescription>
              当前分类还有未保存的修改。留下可继续编辑；放弃将恢复为已保存的值并离开当前分类。
            </AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel>留下</AlertDialogCancel>
            <AlertDialogAction
              variant="destructive"
              onClick={() => confirmPendingSwitch()}
            >
              放弃修改
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>

      <StepUpDialog {...stepUp.dialogProps} />
    </div>
  );
}
