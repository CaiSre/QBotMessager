"use client";

import { useEffect, useMemo, useState } from "react";

import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card";
import {
  Field,
  FieldContent,
  FieldDescription,
  FieldGroup,
  FieldLabel,
  FieldTitle,
} from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { Switch } from "@/components/ui/switch";
import { StepUpDialog } from "@/components/security/step-up-dialog";
import { EmptyHint, ErrorAlert, PageHeader, SuccessAlert } from "@/components/ui";
import { PageState } from "@/components/page-state";
import { SelectField } from "@/components/select-field";
import { useStepUp } from "@/hooks/use-step-up";
import { api, messageOf } from "@/lib/api";
import { useApi } from "@/lib/hooks";
import { isSuperAdmin, useMe } from "@/lib/me";
import type { SettingItem, SystemSettings } from "@/lib/types";

type Draft = Record<string, string | number | boolean>;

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

export default function SettingsPage() {
  const me = useMe();
  const superAdmin = isSuperAdmin(me.role);
  const settings = useApi<SystemSettings>(
    superAdmin ? "/api/admin/settings" : null,
  );
  const [draft, setDraft] = useState<Draft>({});
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const stepUp = useStepUp();

  useEffect(() => {
    const data = settings.data;
    if (!data) return;
    const next: Draft = {};
    for (const group of data.groups) {
      for (const item of group.items) next[item.key] = item.value;
    }
    setDraft(next);
  }, [settings.data]);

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

  function update(key: string, value: string | number | boolean) {
    setDraft((previous) => ({ ...previous, [key]: value }));
  }

  async function save() {
    setSaving(true);
    setError(null);
    setNotice(null);
    try {
      const secretKeys = new Set(
        settings.data?.groups.flatMap((group) =>
          group.items.filter((item) => item.secret).map((item) => item.key),
        ) ?? [],
      );
      const kinds = new Map(
        settings.data?.groups.flatMap((group) =>
          group.items.map((item) => [item.key, item.kind] as const),
        ) ?? [],
      );
      const body: Draft = {};
      for (const [key, value] of Object.entries(draft)) {
        // 敏感项留空表示不修改，避免页面回显误清空已保存的密码
        if (secretKeys.has(key) && value === "") continue;
        // 数值项清空后无法转成合法数字，跳过该项（保持库中原值）
        if ((kinds.get(key) === "int" || kinds.get(key) === "float") && value === "") continue;
        body[key] = value;
      }
      const data = await stepUp.withStepUp(() =>
        api<SystemSettings>("/api/admin/settings", {
          method: "PATCH",
          body,
        }),
      );
      settings.setData(data);
      setNotice("设置已保存并立即生效");
    } catch (err) {
      setError(messageOf(err));
    } finally {
      setSaving(false);
    }
  }

  function renderControl(item: SettingItem) {
    const value = draft[item.key];

    if (item.kind === "bool") {
      return (
        <Field
          key={item.key}
          orientation="horizontal"
          className="rounded-2xl border bg-muted/20 p-3"
        >
          <FieldContent>
            <FieldTitle id={`setting-${item.key}-label`}>{item.label}</FieldTitle>
            <FieldDescription className="text-sm" id={`setting-${item.key}-description`}>
              {item.description}
            </FieldDescription>
          </FieldContent>
          <Switch
            aria-describedby={`setting-${item.key}-description`}
            aria-labelledby={`setting-${item.key}-label`}
            checked={Boolean(value)}
            id={`setting-${item.key}`}
            onCheckedChange={(checked) => update(item.key, checked)}
          />
        </Field>
      );
    }

    if (item.key === "timezone") {
      return (
        <SelectField
          key={item.key}
          description={item.description}
          id={`setting-${item.key}`}
          label={item.label}
          options={timezoneItems}
          value={String(value ?? "")}
          onChange={(next) => update(item.key, next)}
        />
      );
    }

    if (item.kind === "select") {
      return (
        <SelectField
          key={item.key}
          description={item.description}
          id={`setting-${item.key}`}
          label={item.label}
          options={item.options.map((option) => ({ value: option, label: option }))}
          value={String(value ?? "")}
          onChange={(next) => update(item.key, next)}
        />
      );
    }

    return (
      <Field key={item.key} className="gap-2">
        <FieldLabel htmlFor={`setting-${item.key}`}>{item.label}</FieldLabel>
        <Input
          id={`setting-${item.key}`}
          max={item.maximum ?? undefined}
          min={item.minimum ?? undefined}
          placeholder={
            item.secret
              ? item.has_value
                ? "已设置，留空保持不变"
                : "未设置"
              : undefined
          }
          step={item.kind === "float" ? "0.01" : item.kind === "int" ? "1" : undefined}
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
          onChange={(event) => update(item.key, event.target.value)}
        />
        <FieldDescription className="text-sm">{item.description}</FieldDescription>
      </Field>
    );
  }

  return (
    <div>
      <PageHeader
        title="系统设置"
        description="非敏感运行配置保存在数据库中，保存后立即生效，无需重启容器"
        action={
          <Button disabled={saving || !settings.data} onClick={() => void save()}>
            {saving ? "保存中…" : "保存设置"}
          </Button>
        }
      />
      <ErrorAlert message={error ?? settings.error} />
      <SuccessAlert message={notice} />

      <PageState
        empty={!settings.data}
        emptyText="暂无设置数据"
        loading={settings.loading}
        loadingText="正在读取系统设置…"
      >
        {settings.data ? (
          <div className="columns-1 gap-4 xl:columns-2">
            {settings.data.groups.map((group) => (
            <Card key={group.name} size="sm" className="mb-4 break-inside-avoid">
              <CardHeader>
                <CardTitle>{group.name}</CardTitle>
                <CardDescription>
                  共 {group.items.length} 项，修改后点击右上角保存
                </CardDescription>
              </CardHeader>
              <CardContent>
                <FieldGroup className="gap-4">
                  {group.items.map((item) => renderControl(item))}
                </FieldGroup>
              </CardContent>
            </Card>
            ))}
          </div>
        ) : null}
      </PageState>

      <Alert className="mt-4">
        <AlertTitle>仍由环境变量提供</AlertTitle>
        <AlertDescription>
          数据库连接信息、加密主密钥、初始管理员账号与 QQ 引导凭据属于敏感或启动依赖项，
          不在本页修改；机器人凭据请到「机器人」页面维护。SMTP 密码在本页填写后会加密入库，
          不会回显明文。
        </AlertDescription>
      </Alert>
      <StepUpDialog {...stepUp.dialogProps} />
    </div>
  );
}
