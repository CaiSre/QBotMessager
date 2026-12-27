"use client";

import { useEffect, useRef, useState } from "react";
import { SendIcon } from "lucide-react";

import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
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
  CodeBlock,
  CodeBlockActions,
  CodeBlockContent,
  CodeBlockCopyButton,
  CodeBlockLine,
} from "@/components/ui/code-block";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import {
  Select,
  SelectContent,
  SelectGroup,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { Textarea } from "@/components/ui/textarea";
import { EmptyHint, ErrorAlert, PageHeader } from "@/components/ui";
import { useAppName } from "@/hooks/use-app-name";
import { useHighlightedCode } from "@/hooks/use-highlighted-code";
import { useApi } from "@/lib/hooks";
import {
  HOOK_TYPE_LABELS,
  hookTypeLabel,
  type BuiltinHookType,
  type Channel,
} from "@/lib/types";

interface MsgTypeDef {
  value: string;
  label: string;
  showTitle?: boolean;
  showUrl?: boolean;
  showContent?: boolean;
  showAtAll?: boolean;
  contentLabel?: string;
  contentPlaceholder?: string;
  urlLabel?: string;
}

const CODE_LANGUAGES: Record<string, string> = {
  curl: "bash",
  powershell: "powershell",
  python: "python",
};

function CodeSample({ code, language }: { code: string; language: string }) {
  const lines = useHighlightedCode(code, language);

  return (
    <CodeBlock>
      <CodeBlockActions>
        <CodeBlockCopyButton value={code} />
      </CodeBlockActions>
      <CodeBlockContent className="max-h-[420px]" wrap>
        {lines.map((line, index) => (
          <CodeBlockLine key={index}>{line}</CodeBlockLine>
        ))}
      </CodeBlockContent>
    </CodeBlock>
  );
}

const MSG_TYPES: Record<BuiltinHookType, MsgTypeDef[]> = {
  dingtalk: [
    { value: "text", label: "文本 text", showAtAll: true },
    { value: "markdown", label: "Markdown", showTitle: true, showAtAll: true },
    { value: "link", label: "链接 link", showTitle: true, showUrl: true, urlLabel: "跳转链接" },
    {
      value: "actionCard",
      label: "卡片 actionCard",
      showTitle: true,
      showUrl: true,
      urlLabel: "按钮链接",
    },
    {
      value: "feedCard",
      label: "多卡 feedCard",
      showTitle: true,
      showUrl: true,
      showContent: false,
      urlLabel: "卡片链接",
    },
  ],
  wecom: [
    { value: "text", label: "文本 text", showAtAll: true },
    { value: "markdown", label: "Markdown" },
    { value: "markdown_v2", label: "Markdown v2" },
    {
      value: "news",
      label: "图文 news",
      showTitle: true,
      showUrl: true,
      urlLabel: "文章链接",
      contentLabel: "文章描述",
    },
  ],
  feishu: [
    { value: "text", label: "文本 text", showAtAll: true },
    {
      value: "post",
      label: "富文本 post",
      showTitle: true,
      contentLabel: "正文（按行分段）",
    },
  ],
  // GitHub 与 RustFS 需要真实事件结构，不在调试页构造
  github: [],
  rustfs: [],
};

type DebugHookType = "dingtalk" | "wecom" | "feishu";

/** 调试页可构造模板的内置类型：MSG_TYPES 中消息类型非空的三项。 */
const DEBUG_HOOK_TYPES = (Object.keys(MSG_TYPES) as BuiltinHookType[]).filter(
  (hookType): hookType is DebugHookType => MSG_TYPES[hookType].length > 0,
);

/** 只能投递真实事件的内置类型：各自说明，不共用判定。 */
const EVENT_ONLY_HINTS: Partial<Record<BuiltinHookType, { title: string; description: string }>> = {
  github: {
    title: "GitHub 插件",
    description:
      "GitHub 请使用真实事件调试，需通过 X-Hub-Signature-256 校验，调试页不构造模板请求。",
  },
  rustfs: {
    title: "RustFS 插件",
    description: "RustFS 请由桶通知直接投递真实事件，调试页不构造模板请求。",
  },
};

/** 五个内置类型，含需要真实事件的 GitHub 与 RustFS。 */
function isBuiltinHookType(value: string): value is BuiltinHookType {
  return (
    value === "dingtalk" ||
    value === "wecom" ||
    value === "feishu" ||
    value === "github" ||
    value === "rustfs"
  );
}

/** 调试页可构造模板的内置类型。 */
function isDebugHookType(value: string): value is DebugHookType {
  return (DEBUG_HOOK_TYPES as readonly string[]).includes(value);
}

// 无消息类型的内置插件不参与调试页，其列表为空；兜底常量保证取默认类型时不会越界。
const FALLBACK_MSG_TYPE: MsgTypeDef = { value: "text", label: "文本 text" };

/** 取该钩子类型的默认消息类型（各列表的首项）。 */
function defaultMsgType(hookType: DebugHookType): MsgTypeDef {
  return MSG_TYPES[hookType].at(0) ?? FALLBACK_MSG_TYPE;
}

interface PushResult {
  status: number;
  ok: boolean;
  durationMs: number;
  body: string;
}

function prettyBody(text: string): string {
  if (!text.trim()) return "(空响应体)";
  try {
    return JSON.stringify(JSON.parse(text), null, 2);
  } catch {
    return text;
  }
}

/** 调试请求最长等待时间；超时主动中止，避免按钮长时间卡在发送中。 */
const DEBUG_TIMEOUT_MS = 20_000;

/** POSIX shell 单引号字符串转义：内部的 ' 写为 '\''。 */
function shellQuote(value: string): string {
  return `'${value.replace(/'/g, "'\\''")}'`;
}

/** PowerShell 单引号字符串转义：内部的 ' 写为 ''。 */
function powershellQuote(value: string): string {
  return `'${value.replace(/'/g, "''")}'`;
}

function buildPayload(form: {
  hookType: DebugHookType;
  msgType: string;
  title: string;
  content: string;
  url: string;
  atAll: boolean;
}): Record<string, unknown> {
  const title = form.title.trim();
  const content = form.content.trim();
  const url = form.url.trim();
  const at = form.atAll ? { at: { isAtAll: true } } : {};
  const key = `${form.hookType}:${form.msgType}`;

  switch (key) {
    case "dingtalk:text":
      return { msgtype: "text", text: { content }, ...at };
    case "dingtalk:markdown":
      return { msgtype: "markdown", markdown: { title, text: content }, ...at };
    case "dingtalk:link":
      return { msgtype: "link", link: { title, text: content, messageUrl: url } };
    case "dingtalk:actionCard":
      return {
        msgtype: "actionCard",
        actionCard: { title, text: content, singleTitle: "查看详情", singleURL: url },
      };
    case "dingtalk:feedCard":
      return { msgtype: "feedCard", feedCard: { links: [{ title, messageURL: url }] } };
    case "wecom:text":
      return {
        msgtype: "text",
        text: { content, ...(form.atAll ? { mentioned_list: ["@all"] } : {}) },
      };
    case "wecom:markdown":
      return { msgtype: "markdown", markdown: { content } };
    case "wecom:markdown_v2":
      return { msgtype: "markdown_v2", markdown_v2: { content } };
    case "wecom:news":
      return { msgtype: "news", news: { articles: [{ title, description: content, url }] } };
    case "feishu:text":
      return {
        msg_type: "text",
        content: { text: form.atAll ? `${content} <at user_id="all">所有人</at>` : content },
      };
    case "feishu:post": {
      const lines = content.split(/\r?\n/).filter((line) => line.trim());
      return {
        msg_type: "post",
        content: {
          post: { zh_cn: { title, content: lines.map((line) => [{ tag: "text", text: line }]) } },
        },
      };
    }
    default:
      return {};
  }
}

export default function DebugPage() {
  const channels = useApi<Channel[]>("/api/channels");
  const channelList = channels.data ?? [];
  const appName = useAppName();
  const defaultTitle = `${appName} 调试消息`;
  const defaultContent = `这是一条来自 ${appName} 的调试消息。`;

  const [hookType, setHookType] = useState<DebugHookType>("dingtalk");
  const [channelId, setChannelId] = useState("");
  const [token, setToken] = useState("");
  const [msgType, setMsgType] = useState("text");
  const [title, setTitle] = useState(defaultTitle);
  const [content, setContent] = useState(defaultContent);
  const [url, setUrl] = useState("https://example.com");
  const [atAll, setAtAll] = useState(false);

  const [origin, setOrigin] = useState("");
  const [codeTab, setCodeTab] = useState("curl");

  const [sending, setSending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [result, setResult] = useState<PushResult | null>(null);
  const [showToken, setShowToken] = useState(false);

  const initialized = useRef(false);
  const abortRef = useRef<AbortController | null>(null);
  const mountedRef = useRef(false);
  const inputVersionRef = useRef(0);

  // 输入变更后，旧结果与仍在途的响应都必须失效。
  function invalidateResult() {
    inputVersionRef.current += 1;
    abortRef.current?.abort();
    setResult(null);
  }

  useEffect(() => {
    setOrigin(window.location.origin);
  }, []);

  // 应用名称异步到达时，仅同步用户尚未改动的默认标题与正文。
  const previousDefaults = useRef({ title: defaultTitle, content: defaultContent });
  useEffect(() => {
    const previous = previousDefaults.current;
    let changed = false;
    if (title === previous.title && title !== defaultTitle) {
      setTitle(defaultTitle);
      changed = true;
    }
    if (content === previous.content && content !== defaultContent) {
      setContent(defaultContent);
      changed = true;
    }
    if (changed) invalidateResult();
    previousDefaults.current = { title: defaultTitle, content: defaultContent };
  }, [defaultTitle, defaultContent, title, content]);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      abortRef.current?.abort();
    };
  }, []);

  useEffect(() => {
    if (initialized.current) return;
    const first =
      channelList.find(
        (item) => isDebugHookType(item.hook_type) && item.enabled,
      ) ?? channelList.find((item) => isDebugHookType(item.hook_type));
    if (!first || !isDebugHookType(first.hook_type)) return;
    initialized.current = true;
    setHookType(first.hook_type);
    setChannelId(String(first.id));
    setMsgType(defaultMsgType(first.hook_type).value);
    invalidateResult();
  }, [channelList]);

  const selectedChannel = channelList.find((item) => String(item.id) === channelId) ?? null;
  const selectedWechatChannel =
    selectedChannel?.destinations?.some(
      (destination) => destination.provider === "wechat_ilink",
    ) ?? false;
  // 自定义插件没有内置消息模板，选中时只提示，不生成/发送内置 payload。
  const isCustomChannel = Boolean(
    selectedChannel && !isBuiltinHookType(selectedChannel.hook_type),
  );
  // 只能投递真实事件的内置类型不给模板，提示由该类型自己的说明提供。
  const eventOnlyHint =
    selectedChannel && isBuiltinHookType(selectedChannel.hook_type)
      ? EVENT_ONLY_HINTS[selectedChannel.hook_type]
      : undefined;

  const typeDef =
    MSG_TYPES[hookType].find((item) => item.value === msgType) ?? defaultMsgType(hookType);

  function resetChannelToken() {
    // 实际投递通道由 Token 决定，同类型的通道也不能沿用旧凭据。
    initialized.current = true;
    setToken("");
    setShowToken(false);
    invalidateResult();
    setError(null);
  }

  function changeHookType(next: DebugHookType) {
    resetChannelToken();
    setHookType(next);
    if (!MSG_TYPES[next].some((item) => item.value === msgType)) {
      setMsgType(defaultMsgType(next).value);
    }
    setChannelId("");
  }

  function changeChannel(next: string) {
    resetChannelToken();
    setChannelId(next);
    const channel = channelList.find((item) => String(item.id) === next);
    if (!channel || !isDebugHookType(channel.hook_type)) return;
    setHookType(channel.hook_type);
    if (!MSG_TYPES[channel.hook_type].some((item) => item.value === msgType)) {
      setMsgType(defaultMsgType(channel.hook_type).value);
    }
  }

  const payload = buildPayload({ hookType, msgType, title, content, url, atAll });

  const endpoint = `${origin}/webhook/${hookType}`;
  const visibleToken = showToken ? token.trim() : "";
  const authorization = `Bearer ${visibleToken || "<YOUR_TOKEN>"}`;
  const payloadJson = JSON.stringify(payload, null, 2);

  const curlCode = [
    `curl -X POST ${shellQuote(endpoint)} \\`,
    `  -H ${shellQuote(`Authorization: ${authorization}`)} \\`,
    `  -H 'Content-Type: application/json' \\`,
    `  -d ${shellQuote(payloadJson)}`,
  ].join("\n");

  const powershellCode = [
    `$headers = @{ Authorization = ${powershellQuote(authorization)} }`,
    `$body = ${powershellQuote(payloadJson)}`,
    `Invoke-RestMethod -Method Post -Uri ${powershellQuote(endpoint)} \``,
    `  -Headers $headers -ContentType 'application/json; charset=utf-8' \``,
    `  -Body ([System.Text.Encoding]::UTF8.GetBytes($body))`,
  ].join("\n");

  const pythonCode = [
    "import json",
    "import requests",
    "",
    `url = ${JSON.stringify(endpoint)}`,
    `headers = {"Authorization": ${JSON.stringify(authorization)}}`,
    // 用 JSON 字符串字面量承载请求体，可正确处理引号、反斜杠与换行。
    `payload = json.loads(${JSON.stringify(payloadJson)})`,
    "",
    'resp = requests.post(url, headers=headers, json=payload)',
    "print(resp.status_code, resp.text)",
  ].join("\n");

  const codeSamples: Record<string, string> = {
    curl: curlCode,
    powershell: powershellCode,
    python: pythonCode,
  };

  function validate(): string | null {
    if (!token.trim()) return "请填写目标通道的 Webhook Token";
    if (typeDef.showContent !== false && !content.trim()) return "请填写消息内容";
    if (hookType === "dingtalk" && msgType === "feedCard") {
      if (!title.trim()) return "feedCard 需要填写标题";
      if (!url.trim()) return "feedCard 需要填写链接";
    }
    return null;
  }

  async function sendPush() {
    const invalid = validate();
    setError(invalid);
    if (invalid) return;

    const requestVersion = inputVersionRef.current;
    // 重复发送时中止上一请求；卸载时也会 abort，避免卸载后 setState。
    abortRef.current?.abort();
    const controller = new AbortController();
    abortRef.current = controller;
    let timedOut = false;
    const timer = setTimeout(() => {
      timedOut = true;
      controller.abort();
    }, DEBUG_TIMEOUT_MS);
    const isActive = () => mountedRef.current && abortRef.current === controller;
    const isCurrent = () =>
      isActive() && inputVersionRef.current === requestVersion;

    setSending(true);
    setResult(null);
    const started = performance.now();
    try {
      const response = await fetch(`/webhook/${hookType}`, {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Authorization: `Bearer ${token.trim()}`,
          "X-QBot-Debug": "1",
        },
        body: JSON.stringify(payload),
        signal: controller.signal,
      });
      const text = await response.text();
      if (!isCurrent()) return;
      setResult({
        status: response.status,
        ok: response.ok,
        durationMs: performance.now() - started,
        body: prettyBody(text),
      });
    } catch (err) {
      if (!isCurrent()) return;
      const aborted = err instanceof Error && err.name === "AbortError";
      setResult({
        status: 0,
        ok: false,
        durationMs: performance.now() - started,
        body: timedOut
          ? "请求超时（20 秒），请确认服务可用后重试"
          : aborted
            ? "请求已取消"
            : "网络异常，无法连接服务，请检查网络或服务状态后重试",
      });
    } finally {
      clearTimeout(timer);
      if (isActive()) {
        abortRef.current = null;
        setSending(false);
      }
    }
  }

  const hookTypeItems = DEBUG_HOOK_TYPES.map((item) => ({
    label: HOOK_TYPE_LABELS[item],
    value: item,
  }));
  const typeItems = MSG_TYPES[hookType].map((item) => ({ label: item.label, value: item.value }));
  const channelItems = channelList.map((item) => ({
    label: `${isBuiltinHookType(item.hook_type) ? hookTypeLabel(item.hook_type) : "自定义插件"} #${item.id}${
      item.enabled ? "" : "（停用）"
    }`,
    value: String(item.id),
  }));
  const legacyTargetError =
    result?.status === 400 &&
    /(openid|group_openid|wechat_user_id|投递目标)/i.test(result.body);

  return (
    <div>
      <PageHeader
        title="推送调试"
        description="按钩子类型填写消息参数，右侧实时生成请求代码，并向通道配置的 QQ / 微信目标试发消息"
      />
      <ErrorAlert message={error ?? channels.error} />

      {isCustomChannel ? (
        <Alert className="mb-4">
          <AlertTitle>自定义插件</AlertTitle>
          <AlertDescription>
            自定义插件需按其配置自行构造请求，调试页仅支持内置插件模板。
          </AlertDescription>
        </Alert>
      ) : null}
      {eventOnlyHint ? (
        <Alert className="mb-4">
          <AlertTitle>{eventOnlyHint.title}</AlertTitle>
          <AlertDescription>{eventOnlyHint.description}</AlertDescription>
        </Alert>
      ) : null}
      {selectedWechatChannel ? (
        <Alert className="mb-4">
          <AlertTitle>微信 iLink</AlertTitle>
          <AlertDescription>
            测试消息会真实投递到通道配置的微信接收人。请先完成扫码登录与接收人绑定，并确认目标微信最近私聊过机器人；发送后在「投递记录」检查 target 状态。
          </AlertDescription>
        </Alert>
      ) : null}

      {/*
        钩子类型与通道决定还能不能继续调试：选中自定义插件或仅支持真实事件的插件时若把它们
        和模板表单一起隐藏，用户只能刷新页面才能切走，因此始终保留在可见区域。
      */}
      <Card className="mb-6">
        <CardHeader>
          <CardTitle>选择通道</CardTitle>
          <CardDescription>
            切换通道或钩子类型会清空 Webhook Token，请重新粘贴目标通道的令牌。
          </CardDescription>
        </CardHeader>
        <CardContent>
          <div className="grid gap-4 sm:grid-cols-2">
            <div className="flex flex-col gap-2">
              <Label htmlFor="debug-hook-type">钩子类型</Label>
              <Select
                items={hookTypeItems}
                value={hookType}
                onValueChange={(value) => {
                  const next = String(value);
                  if (isDebugHookType(next)) changeHookType(next);
                }}
              >
                <SelectTrigger className="w-full" id="debug-hook-type">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent alignItemWithTrigger={false}>
                  <SelectGroup>
                    {hookTypeItems.map((item) => (
                      <SelectItem key={item.value} value={item.value}>
                        {item.label}
                      </SelectItem>
                    ))}
                  </SelectGroup>
                </SelectContent>
              </Select>
            </div>
            <div className="flex flex-col gap-2">
              <Label htmlFor="debug-channel">Webhook 通道</Label>
              <Select
                items={channelItems}
                value={channelId}
                onValueChange={(value) => changeChannel(String(value))}
              >
                <SelectTrigger className="w-full" id="debug-channel">
                  <SelectValue placeholder="选择通道以同步钩子类型" />
                </SelectTrigger>
                <SelectContent alignItemWithTrigger={false}>
                  <SelectGroup>
                    {channelItems.map((item) => (
                      <SelectItem key={item.value} value={item.value}>
                        {item.label}
                      </SelectItem>
                    ))}
                  </SelectGroup>
                </SelectContent>
              </Select>
              <p className="text-sm text-muted-foreground">
                {channels.loading
                  ? "正在加载通道…"
                  : channels.error
                    ? "通道加载失败，请刷新重试。"
                    : channelList.length === 0
                      ? "还没有通道？先到「投递中心」页面新增。"
                      : "选择通道后会自动同步钩子类型。"}
              </p>
            </div>
          </div>
        </CardContent>
      </Card>

      <div
        className={
          isCustomChannel || eventOnlyHint ? "hidden" : "grid gap-6 lg:grid-cols-2"
        }
      >
        {/* 左侧：参数表单 */}
        <Card className="self-start">
          <CardHeader>
            <CardTitle>消息参数</CardTitle>
            <CardDescription>
              测试消息会真实发送到 Webhook Token 对应的通道，请确认接收目标。
            </CardDescription>
          </CardHeader>
          <CardContent>
            <div className="flex flex-col gap-4">
              <Alert>
                <AlertTitle>目标由通道配置决定</AlertTitle>
                <AlertDescription>
                  调试页不再接受目标字段。请求体顶层出现 openid、group_openid 或
                  wechat_user_id 时服务端返回 400；如需新目标，请到「投递中心」调整通道。
                </AlertDescription>
              </Alert>
              <div className="flex flex-col gap-2">
                <Label htmlFor="debug-msg-type">消息类型</Label>
                <Select
                  items={typeItems}
                  value={msgType}
                  onValueChange={(value) => {
                    setMsgType(String(value));
                    invalidateResult();
                  }}
                >
                  <SelectTrigger className="w-full" id="debug-msg-type">
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent alignItemWithTrigger={false}>
                    <SelectGroup>
                      {typeItems.map((item) => (
                        <SelectItem key={item.value} value={item.value}>
                          {item.label}
                        </SelectItem>
                      ))}
                    </SelectGroup>
                  </SelectContent>
                </Select>
              </div>

              <div className="flex flex-col gap-2">
                <Label htmlFor="debug-token">Webhook Token</Label>
                <Input
                  id="debug-token"
                  type={showToken ? "text" : "password"}
                  placeholder="粘贴通道令牌"
                  value={token}
                  onChange={(event) => {
                    // 加载较慢时，已手动填写凭据的用户不应被自动切到首个通道。
                    initialized.current = true;
                    setToken(event.target.value);
                    invalidateResult();
                    setError(null);
                  }}
                />
                <Button
                  aria-label={showToken ? "隐藏 Webhook Token" : "显示 Webhook Token"}
                  className="mt-1 self-start"
                  size="sm"
                  type="button"
                  variant="ghost"
                  onClick={() => setShowToken((value) => !value)}
                >
                  {showToken ? "隐藏" : "显示"}
                </Button>
                <p className="text-sm text-muted-foreground">
                  Webhook Token 是通道创建或轮换时仅展示一次的明文，系统不会再次提供；如已遗失，请到「投递中心」轮换令牌。
                </p>
              </div>

              {typeDef.showTitle ? (
                <div className="flex flex-col gap-2">
                  <Label htmlFor="debug-title">标题</Label>
                  <Input
                    id="debug-title"
                    value={title}
                    onChange={(event) => {
                      setTitle(event.target.value);
                      invalidateResult();
                    }}
                  />
                </div>
              ) : null}

              {typeDef.showContent !== false ? (
                <div className="flex flex-col gap-2">
                  <Label htmlFor="debug-content">{typeDef.contentLabel ?? "消息内容"}</Label>
                  <Textarea
                    id="debug-content"
                    rows={6}
                    placeholder={typeDef.contentPlaceholder}
                    value={content}
                    onChange={(event) => {
                      setContent(event.target.value);
                      invalidateResult();
                    }}
                  />
                  <p className="text-sm text-muted-foreground">
                    支持 Markdown；实际渲染取决于钩子适配器与 QQ 消息限制。
                  </p>
                </div>
              ) : null}

              {typeDef.showUrl ? (
                <div className="flex flex-col gap-2">
                  <Label htmlFor="debug-url">{typeDef.urlLabel ?? "链接"}</Label>
                  <Input
                    id="debug-url"
                    value={url}
                    onChange={(event) => {
                      setUrl(event.target.value);
                      invalidateResult();
                    }}
                  />
                </div>
              ) : null}

              {typeDef.showAtAll ? (
                <div className="flex items-center gap-2">
                  <Switch
                    checked={atAll}
                    id="debug-at-all"
                    onCheckedChange={(value) => {
                      setAtAll(value);
                      invalidateResult();
                    }}
                  />
                  <Label htmlFor="debug-at-all">@ 所有人</Label>
                </div>
              ) : null}

              <Button className="mt-1" disabled={sending} onClick={() => void sendPush()}>
                <SendIcon />
                {sending ? "发送中…" : "发送测试消息"}
              </Button>
            </div>
          </CardContent>
        </Card>

        {/* 右侧：代码 + 结果 */}
        <div className="flex min-w-0 flex-col gap-6">
          <Card>
            <CardHeader>
              <CardTitle>请求代码</CardTitle>
              <CardDescription>
                {visibleToken
                  ? "预览和复制的代码包含明文 Token，请勿分享。"
                  : "预览和复制的代码使用 <YOUR_TOKEN> 占位。填写 Token 后点击「显示」即可包含明文。"}
              </CardDescription>
            </CardHeader>
            <CardContent>
              <Tabs value={codeTab} onValueChange={(value) => setCodeTab(String(value))}>
                <TabsList>
                  <TabsTrigger value="curl">cURL</TabsTrigger>
                  <TabsTrigger value="powershell">PowerShell</TabsTrigger>
                  <TabsTrigger value="python">Python</TabsTrigger>
                </TabsList>
                {Object.entries(codeSamples).map(([key, code]) => (
                  <TabsContent key={key} value={key}>
                    <CodeSample code={code} language={CODE_LANGUAGES[key] ?? "text"} />
                  </TabsContent>
                ))}
              </Tabs>
            </CardContent>
          </Card>

          <Card>
            <CardHeader>
              <CardTitle>消息结果</CardTitle>
              <CardDescription>
                服务端实际处理消息后显示 Webhook 响应与目标解析结果
              </CardDescription>
              {result ? (
                <CardAction>
                  <div className="flex items-center gap-2">
                    <Badge
                      className={
                        result.ok
                          ? "bg-emerald-600/10 text-emerald-700 dark:bg-emerald-500/15 dark:text-emerald-400"
                          : undefined
                      }
                      variant={result.ok ? undefined : "destructive"}
                    >
                      {result.status === 0 ? "网络异常" : `HTTP ${result.status}`}
                    </Badge>
                    <span className="text-sm text-muted-foreground">
                      {result.durationMs.toFixed(0)} ms
                    </span>
                  </div>
                </CardAction>
              ) : null}
            </CardHeader>
            <CardContent>
              {legacyTargetError ? (
                <Alert className="mb-4" variant="destructive">
                  <AlertTitle>请求体目标字段已停用</AlertTitle>
                  <AlertDescription>
                    服务端拒绝了请求体中的投递目标。请删除 openid、group_openid 或
                    wechat_user_id，并到「投递中心」修改通道目标后重试。
                  </AlertDescription>
                </Alert>
              ) : null}
              {result ? (
                <pre className="max-h-[360px] overflow-auto rounded-2xl bg-muted p-4 font-mono text-sm leading-relaxed whitespace-pre-wrap break-all">
                  <code>{result.body}</code>
                </pre>
              ) : (
                <EmptyHint>还没有发送测试消息</EmptyHint>
              )}
            </CardContent>
          </Card>
        </div>
      </div>
    </div>
  );
}
