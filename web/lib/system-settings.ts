import type {
  DeploymentInfo,
  SettingGroup,
  SettingItem,
} from "./types";

/** 分类 slug：与前端路由 hash 及顺序保持一致。 */
export type CategorySlug =
  | "site"
  | "network"
  | "account"
  | "mail"
  | "qq"
  | "wechat"
  | "queue"
  | "retention"
  | "deployment";

export interface SettingsCategory {
  slug: CategorySlug;
  /** 与后端 `groups[].name` 完全一致的分组名称。 */
  name: string;
  description: string;
  readOnly?: boolean;
}

/** 设置页分类顺序：8 个可编辑分类 + 1 个只读「启动与部署」。 */
export const SETTINGS_CATEGORIES: readonly SettingsCategory[] = [
  {
    slug: "site",
    name: "站点与访问",
    description: "站点地址、应用名称、时区与 Webhook 请求限制",
  },
  {
    slug: "network",
    name: "网络与反向代理",
    description: "反向代理转发头信任范围，修改后下一请求立即生效",
  },
  {
    slug: "account",
    name: "账号与安全",
    description: "注册、会话 Cookie、通行密钥与登录保护",
  },
  {
    slug: "mail",
    name: "邮件服务",
    description: "SMTP 连接与邮箱验证码发码限制",
  },
  {
    slug: "qq",
    name: "QQ 推送",
    description: "QQ 接口地址、频控与消息内容长度限制",
  },
  {
    slug: "wechat",
    name: "微信 iLink",
    description: "iLink 渠道版本与 context_token 推送额度",
  },
  {
    slug: "queue",
    name: "推送队列",
    description: "全局与单用户积压上限，修改后下一次入队生效",
  },
  {
    slug: "retention",
    name: "数据保留",
    description: "各类数据保留窗口与清理任务排期",
  },
  {
    slug: "deployment",
    name: "启动与部署",
    description: "环境变量提供的启动配置与配置状态（只读）",
    readOnly: true,
  },
];

export const DEFAULT_CATEGORY: CategorySlug = "site";
export const READONLY_CATEGORY: CategorySlug = "deployment";

/** 从 URL hash 解析分类；空值或未知值返回 null。 */
export function categoryFromHash(hash: string): CategorySlug | null {
  const raw = hash.trim().replace(/^#/, "");
  if (!raw) return null;
  return SETTINGS_CATEGORIES.find((category) => category.slug === raw)?.slug ?? null;
}

export function categoryHref(slug: CategorySlug): string {
  return `#${slug}`;
}

export function categoryBySlug(slug: CategorySlug): SettingsCategory {
  return (
    SETTINGS_CATEGORIES.find((category) => category.slug === slug) ??
    SETTINGS_CATEGORIES[0]!
  );
}

export function categoryByName(name: string): SettingsCategory | null {
  return SETTINGS_CATEGORIES.find((category) => category.name === name) ?? null;
}

export type DraftValue = string | boolean;
export type DraftMap = Record<string, DraftValue>;
export type SettingPayloadValue = boolean | number | string;

/** 各文本设置与后端 `CATALOG` 一致的最大字符数；未单列的默认 512。 */
const STRING_MAX_LENGTHS: Record<string, number> = {
  app_name: 64,
  timezone: 64,
  trusted_proxies: 2048,
  cookie_name: 64,
  rp_id: 255,
  rp_name: 128,
  smtp_host: 255,
  smtp_username: 255,
  smtp_from: 255,
  qq_host: 255,
  wechat_ilink_channel_version: 32,
};
const DEFAULT_STRING_MAX_LENGTH = 512;

export function maxLengthForItem(item: Pick<SettingItem, "key">): number {
  return STRING_MAX_LENGTHS[item.key] ?? DEFAULT_STRING_MAX_LENGTH;
}

function charLength(value: string): number {
  return Array.from(value).length;
}

/** 控件值 → 可编辑草稿：数字转字符串，开关保持布尔，敏感项始终留空。 */
export function valueToDraft(
  item: Pick<SettingItem, "kind" | "secret">,
  value: SettingPayloadValue,
): DraftValue {
  if (item.secret) return "";
  if (item.kind === "bool") {
    if (typeof value === "boolean") return value;
    return String(value).trim().toLowerCase() === "true";
  }
  return typeof value === "string" ? value : String(value ?? "");
}

export function savedDraftValue(item: SettingItem): DraftValue {
  return valueToDraft(item, item.value);
}

export function defaultDraftValue(item: SettingItem): DraftValue {
  return valueToDraft(item, item.default);
}

export function buildDraft(groups: readonly SettingGroup[]): DraftMap {
  const draft: DraftMap = {};
  for (const group of groups) {
    for (const item of group.items) {
      draft[item.key] = savedDraftValue(item);
    }
  }
  return draft;
}

/** 把某分类的草稿恢复为已保存值（用于放弃修改），不触碰其他分类。 */
export function resetCategoryDraft(
  draft: DraftMap,
  group: SettingGroup,
): DraftMap {
  const next = { ...draft };
  for (const item of group.items) {
    next[item.key] = savedDraftValue(item);
  }
  return next;
}

/** 比较草稿与已保存值；敏感项只有非空才表示要修改密码。 */
export function isItemDirty(
  item: SettingItem,
  draftValue: DraftValue | undefined,
): boolean {
  if (draftValue === undefined) return false;
  if (item.secret) {
    return typeof draftValue === "string" ? draftValue !== "" : true;
  }
  if (item.kind === "bool") {
    return Boolean(draftValue) !== Boolean(item.value);
  }
  if (item.kind === "int" || item.kind === "float") {
    return String(draftValue).trim() !== String(item.value);
  }
  return String(draftValue).trim() !== String(item.value ?? "").trim();
}

export function categoryDirtyKeys(
  group: SettingGroup,
  draft: DraftMap,
): string[] {
  const keys: string[] = [];
  for (const item of group.items) {
    if (isItemDirty(item, draft[item.key])) keys.push(item.key);
  }
  return keys;
}

export function categoryHasChanges(
  group: SettingGroup,
  draft: DraftMap,
): boolean {
  return group.items.some((item) => isItemDirty(item, draft[item.key]));
}

/** 仅构造当前分类的脏字段 PATCH 请求体。 */
export function buildCategoryPatch(
  group: SettingGroup,
  draft: DraftMap,
): Record<string, SettingPayloadValue> {
  const patch: Record<string, SettingPayloadValue> = {};
  for (const item of group.items) {
    const value = draft[item.key];
    if (value === undefined || !isItemDirty(item, value)) continue;
    if (item.secret) {
      // 留空表示保持原值；非空才作为新密码提交。
      if (value !== "") patch[item.key] = String(value);
      continue;
    }
    if (item.kind === "bool") {
      patch[item.key] = Boolean(value);
      continue;
    }
    if (item.kind === "int" || item.kind === "float") {
      const raw = String(value).trim();
      const parsed = Number(raw);
      patch[item.key] = Number.isFinite(parsed) ? parsed : raw;
      continue;
    }
    patch[item.key] = String(value).trim();
  }
  return patch;
}

export function canRestoreDefault(item: Pick<SettingItem, "secret">): boolean {
  return !item.secret;
}

export function isDraftAtDefault(item: SettingItem, value: DraftValue | undefined): boolean {
  if (item.secret || value === undefined) return false;
  const def = defaultDraftValue(item);
  if (item.kind === "bool") return Boolean(value) === Boolean(def);
  if (item.kind === "int" || item.kind === "float") {
    return String(value).trim() === String(def).trim();
  }
  return String(value).trim() === String(def).trim();
}

const COOKIE_TOKEN_RE = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/;

/** 字段级本地校验；通过返回 null，否则返回展示在字段下方的中文错误。 */
export function validateItem(
  item: SettingItem,
  value: DraftValue | undefined,
): string | null {
  if (value === undefined) return null;
  if (item.kind === "bool") {
    return typeof value === "boolean" ? null : "开关状态格式不正确";
  }
  if (item.kind === "int" || item.kind === "float") {
    const raw = String(value).trim();
    if (raw === "") return "请填写数值";
    const num = Number(raw);
    if (!Number.isFinite(num)) return "请输入有效数字";
    if (item.kind === "int" && !Number.isInteger(num)) return "请输入整数";
    const min = item.minimum;
    const max = item.maximum;
    if (min !== null && num < min) {
      return max !== null
        ? `取值范围为 ${min}~${max}`
        : `不能小于 ${min}`;
    }
    if (max !== null && num > max) {
      return min !== null
        ? `取值范围为 ${min}~${max}`
        : `不能大于 ${max}`;
    }
    return null;
  }

  const raw = String(value);
  if (item.secret) {
    if (raw === "") return null;
    const max = maxLengthForItem(item);
    if (charLength(raw) > max) return `不能超过 ${max} 个字符`;
    return null;
  }

  const text = raw.trim();
  if (item.key === "app_name" && text === "") return "应用名称不能为空";
  if (item.key === "cookie_name") {
    if (text === "") return "会话 Cookie 名称不能为空";
    if (text.startsWith("__Host-") || text.startsWith("__Secure-")) {
      return "Cookie 名称不能以 __Host- 或 __Secure- 开头";
    }
    if (!COOKIE_TOKEN_RE.test(text)) {
      return "Cookie 名称只能包含 RFC 6265 token 字符";
    }
  }
  if (item.key === "qq_host" && text === "") return "QQ API 域名不能为空";

  const max = maxLengthForItem(item);
  if (charLength(text) > max) {
    return item.key === "cookie_name"
      ? `Cookie 名称不能超过 ${max} 个字符`
      : `不能超过 ${max} 个字符`;
  }
  if (
    item.kind === "select" &&
    item.options.length > 0 &&
    !item.options.includes(text)
  ) {
    return "请选择有效选项";
  }
  return null;
}

/** 仅校验有改动的字段；未改动项沿用服务端已保存值，不因旧数据超范围阻塞页面。 */
export function validateDirtyItems(
  items: readonly SettingItem[],
  draft: DraftMap,
): Record<string, string> {
  const errors: Record<string, string> = {};
  for (const item of items) {
    const value = draft[item.key];
    if (!isItemDirty(item, value)) continue;
    const error = validateItem(item, value);
    if (error) errors[item.key] = error;
  }
  return errors;
}

export interface SettingBadgeState {
  environment: boolean;
  customized: boolean;
  unsaved: boolean;
}

/** 例外徽标状态：默认项不产生任何徽标。 */
export function itemBadgeState(
  item: SettingItem,
  draftValue: DraftValue | undefined,
): SettingBadgeState {
  const environment = item.source === "environment";
  const customized = item.secret
    ? Boolean(item.has_value)
    : item.value !== item.default;
  const unsaved = isItemDirty(item, draftValue);
  return { environment, customized, unsaved };
}

export interface SettingsSection {
  title: string;
  items: SettingItem[];
}

/** 按 `section` 顺序分组；空串小节不展示标题。 */
export function groupItemsBySection(
  items: readonly SettingItem[],
): SettingsSection[] {
  const sections: SettingsSection[] = [];
  for (const item of items) {
    const title = item.section ?? "";
    const last = sections[sections.length - 1];
    if (last && last.title === title) {
      last.items.push(item);
    } else {
      sections.push({ title, items: [item] });
    }
  }
  return sections;
}

export interface SettingSearchResult {
  slug: CategorySlug;
  categoryName: string;
  item: SettingItem;
}

/** 跨 8 个可编辑分类按名称、key、说明搜索；空查询返回空列表。 */
export function searchSettings(
  groups: readonly SettingGroup[],
  query: string,
): SettingSearchResult[] {
  const needle = query.trim().toLowerCase();
  if (!needle) return [];
  const byName = new Map(groups.map((group) => [group.name, group]));
  const results: SettingSearchResult[] = [];
  for (const category of SETTINGS_CATEGORIES) {
    if (category.readOnly) continue;
    const group = byName.get(category.name);
    if (!group) continue;
    for (const item of group.items) {
      const haystack = `${item.label}\n${item.key}\n${item.description}`.toLowerCase();
      if (haystack.includes(needle)) {
        results.push({
          slug: category.slug,
          categoryName: category.name,
          item,
        });
      }
    }
  }
  return results;
}

export type SettingsPanel =
  | { mode: "category"; slug: CategorySlug }
  | { mode: "search"; query: string };

/** 搜索框非空时展示搜索结果，否则回到当前分类（空搜索保持原分类）。 */
export function resolvePanel(
  activeCategory: CategorySlug,
  query: string,
): SettingsPanel {
  const trimmed = query.trim();
  return trimmed
    ? { mode: "search", query: trimmed }
    : { mode: "category", slug: activeCategory };
}

export interface DeploymentRow {
  label: string;
  value: string;
  tags?: string[];
}

const APP_MODE_LABELS: Record<DeploymentInfo["app_mode"], string> = {
  all: "全部（HTTP + worker）",
  web: "仅 HTTP",
  worker: "仅 worker",
};

/** 只读启动信息展示行：只读取白名单字段，不拼接任何敏感原文。 */
export function deploymentRows(deployment: DeploymentInfo): DeploymentRow[] {
  const rows: DeploymentRow[] = [
    {
      label: "运行模式",
      value: APP_MODE_LABELS[deployment.app_mode] ?? deployment.app_mode,
    },
    { label: "推送分片总数", value: String(deployment.worker_shards) },
    {
      label: "本进程分片序号",
      value: deployment.worker_shard_indices.join(", ") || "—",
    },
    { label: "HTTP 监听端口", value: String(deployment.http_port) },
    {
      label: "worker 健康探针地址",
      value:
        deployment.worker_health_bind ??
        "未单独配置（默认 127.0.0.1:$PORT）",
    },
    {
      label: "Actix worker 线程数",
      value: String(deployment.actix_workers),
    },
    { label: "前端静态目录", value: deployment.static_dir || "（空）" },
    { label: "数据库连接池大小", value: String(deployment.db_pool_size) },
    {
      label: "数据库连接池溢出上限",
      value: String(deployment.db_max_overflow),
    },
    {
      label: "数据库连接池获取超时（秒）",
      value: String(deployment.db_pool_timeout),
    },
    {
      label: "QQ 接口主机白名单",
      value: deployment.qq_allowed_hosts.join(", ") || "—",
      tags: deployment.qq_allowed_hosts,
    },
    {
      label: "数据库连接",
      value: deployment.mysql_configured ? "已配置" : "未配置",
    },
    {
      label: "加密主密钥",
      value: deployment.app_secret_key_configured ? "已配置" : "未配置",
    },
    {
      label: "敏感字段存储",
      value: deployment.plaintext_secrets ? "明文模式" : "加密存储",
    },
    {
      label: "引导所有者",
      value: deployment.bootstrap_owner_configured ? "已配置" : "未配置",
    },
  ];
  return rows;
}
