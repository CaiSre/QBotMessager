"use client";

import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card";
import { Label } from "@/components/ui/label";
import { Switch } from "@/components/ui/switch";
import type { SecuritySettings } from "@/lib/types";

export function RegistrationCard({
  settings,
  onToggle,
}: {
  settings: SecuritySettings | null;
  onToggle: (value: boolean) => void;
}) {
  const sourceNote = settings
    ? settings.register_enabled_source === "database"
      ? "（当前由管理后台覆盖）"
      : "（当前为默认值）"
    : "";

  return (
    <Card>
      <CardHeader>
        <CardTitle>注册入口</CardTitle>
        <CardDescription>
          默认关闭；开启后持有邀请码的用户才能注册{sourceNote}
        </CardDescription>
      </CardHeader>
      <CardContent>
        <div className="flex items-center gap-2">
          <Switch
            checked={settings?.register_enabled ?? false}
            id="register-enabled"
            onCheckedChange={onToggle}
          />
          <Label htmlFor="register-enabled">允许凭邀请码注册</Label>
        </div>
      </CardContent>
    </Card>
  );
}
