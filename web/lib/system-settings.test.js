import { describe, expect, test } from "bun:test";

import {
  SETTINGS_CATEGORIES,
  buildCategoryPatch,
  buildDraft,
  canRestoreDefault,
  categoryDirtyKeys,
  categoryFromHash,
  defaultDraftValue,
  deploymentRows,
  groupItemsBySection,
  isDraftAtDefault,
  isItemDirty,
  itemBadgeState,
  maxLengthForItem,
  resetCategoryDraft,
  resolvePanel,
  searchSettings,
  validateDirtyItems,
  validateItem,
  valueToDraft,
} from "./system-settings.ts";

function item(overrides = {}) {
  return {
    key: "qq_qps",
    label: "QPS",
    description: "每秒请求数",
    section: "",
    kind: "int",
    value: 5,
    default: 5,
    minimum: 1,
    maximum: 1000,
    options: [],
    source: "default",
    secret: false,
    has_value: null,
    ...overrides,
  };
}

function group(name, items) {
  return { name, items };
}

describe("分类与 hash", () => {
  test("分类顺序固定为 8 个可编辑分类加 1 个只读分类", () => {
    expect(SETTINGS_CATEGORIES.map((category) => category.slug)).toEqual([
      "site",
      "network",
      "account",
      "mail",
      "qq",
      "wechat",
      "queue",
      "retention",
      "deployment",
    ]);
    expect(SETTINGS_CATEGORIES.filter((category) => category.readOnly)).toHaveLength(1);
    expect(SETTINGS_CATEGORIES[8]).toMatchObject({
      slug: "deployment",
      name: "启动与部署",
      readOnly: true,
    });
  });

  test("hash 解析合法分类并在空值或未知值返回 null", () => {
    expect(categoryFromHash("#qq")).toBe("qq");
    expect(categoryFromHash("#deployment")).toBe("deployment");
    expect(categoryFromHash("retention")).toBe("retention");
    expect(categoryFromHash("")).toBeNull();
    expect(categoryFromHash("#unknown")).toBeNull();
  });
});

describe("草稿转换与脏字段", () => {
  const boolItem = item({
    key: "trust_proxy",
    kind: "bool",
    value: true,
    default: false,
  });
  const floatItem = item({
    key: "qq_min_interval",
    kind: "float",
    value: 0.21,
    default: 0.21,
    minimum: 0,
    maximum: 60,
  });
  const textItem = item({
    key: "theme_note",
    kind: "str",
    value: "QBotMessager",
    default: "QBotMessager",
    minimum: null,
    maximum: null,
  });
  const secretItem = item({
    key: "smtp_password",
    kind: "str",
    value: "",
    default: "",
    minimum: null,
    maximum: null,
    secret: true,
    has_value: true,
  });

  test("数字转为字符串草稿、开关保持布尔、敏感项始终留空", () => {
    expect(valueToDraft(item(), 65536)).toBe("65536");
    expect(valueToDraft(floatItem, 0.21)).toBe("0.21");
    expect(valueToDraft(boolItem, true)).toBe(true);
    expect(valueToDraft(boolItem, "false")).toBe(false);
    expect(valueToDraft(secretItem, "should-not-leak")).toBe("");
    expect(defaultDraftValue(boolItem)).toBe(false);
    expect(defaultDraftValue(secretItem)).toBe("");
  });

  test("默认草稿与恢复默认判断", () => {
    expect(isDraftAtDefault(item(), "5")).toBe(true);
    expect(isDraftAtDefault(item(), " 5 ")).toBe(true);
    expect(isDraftAtDefault(item(), "6")).toBe(false);
    expect(isDraftAtDefault(boolItem, false)).toBe(true);
    expect(isDraftAtDefault(boolItem, true)).toBe(false);
    expect(isDraftAtDefault(secretItem, "")).toBe(false);
    expect(canRestoreDefault(item())).toBe(true);
    expect(canRestoreDefault(secretItem)).toBe(false);
  });

  test("只有偏离已保存值的字段进入 PATCH 请求体", () => {
    const items = [item(), boolItem, textItem, secretItem];
    const draft = buildDraft([group("站点与访问", items)]);
    expect(Object.keys(draft)).toEqual([
      "qq_qps",
      "trust_proxy",
      "theme_note",
      "smtp_password",
    ]);
    expect(categoryDirtyKeys(group("站点与访问", items), draft)).toEqual([]);
    expect(buildCategoryPatch(group("站点与访问", items), draft)).toEqual({});

    const edited = {
      ...draft,
      qq_qps: " 12 ",
      trust_proxy: false,
      theme_note: "  我的推送台  ",
      smtp_password: "",
    };
    expect(categoryDirtyKeys(group("站点与访问", items), edited)).toEqual([
      "qq_qps",
      "trust_proxy",
      "theme_note",
    ]);
    expect(buildCategoryPatch(group("站点与访问", items), edited)).toEqual({
      qq_qps: 12,
      trust_proxy: false,
      theme_note: "我的推送台",
    });

    // 敏感项留空不提交；填写非空才作为新密码提交，空格也保留。
    const secretEdited = { ...draft, smtp_password: " pw " };
    expect(buildCategoryPatch(group("站点与访问", items), secretEdited)).toEqual({
      smtp_password: " pw ",
    });
    expect(
      buildCategoryPatch(group("站点与访问", items), { ...draft, smtp_password: "" }),
    ).toEqual({});
  });

  test("放弃修改只重置当前分类草稿", () => {
    const siteItem = item({ key: "app_name", kind: "str", value: "旧名", default: "QBotMessager", minimum: null, maximum: null });
    const queueItem = item({ key: "push_queue_max", value: 200, default: 200 });
    const draft = { app_name: "新名", push_queue_max: "300" };
    const reset = resetCategoryDraft(draft, group("站点与访问", [siteItem]));
    expect(reset).toEqual({ app_name: "旧名", push_queue_max: "300" });
  });
});

describe("本地校验", () => {
  test("必填项：应用名称、Cookie 名称与 QQ 域名", () => {
    const appName = item({ key: "app_name", label: "应用名称", kind: "str", value: "QBotMessager", default: "QBotMessager", minimum: null, maximum: null });
    expect(validateItem(appName, "")).toBe("应用名称不能为空");
    expect(validateItem(appName, "   ")).toBe("应用名称不能为空");
    expect(validateItem(appName, "我的推送台")).toBeNull();

    const cookie = item({ key: "cookie_name", label: "会话 Cookie 名称", kind: "str", value: "sid", default: "sid", minimum: null, maximum: null });
    expect(validateItem(cookie, "")).toBe("会话 Cookie 名称不能为空");
    expect(validateItem(cookie, "bad name")).toBe("Cookie 名称只能包含 RFC 6265 token 字符");
    expect(validateItem(cookie, "sid;evil")).toBe("Cookie 名称只能包含 RFC 6265 token 字符");
    expect(validateItem(cookie, "会话")).toBe("Cookie 名称只能包含 RFC 6265 token 字符");
    expect(validateItem(cookie, "__Host-sid")).toBe("Cookie 名称不能以 __Host- 或 __Secure- 开头");
    expect(validateItem(cookie, "__Secure-sid")).toBe("Cookie 名称不能以 __Host- 或 __Secure- 开头");
    expect(validateItem(cookie, "x".repeat(65))).toBe("Cookie 名称不能超过 64 个字符");
    expect(validateItem(cookie, "qbot_sid")).toBeNull();
    expect(validateItem(cookie, "a!#$%&'*+^`|~")).toBeNull();

    const qqHost = item({ key: "qq_host", label: "QQ API 域名", kind: "str", value: "https://api.bot.qq.com", default: "https://api.bot.qq.com", minimum: null, maximum: null });
    expect(validateItem(qqHost, "   ")).toBe("QQ API 域名不能为空");
    expect(validateItem(qqHost, "https://api.bot.qq.com")).toBeNull();
  });

  test("数值字段：空值、非数字、整数与范围边界", () => {
    const intItem = item({ minimum: 1, maximum: 1000 });
    expect(validateItem(intItem, "")).toBe("请填写数值");
    expect(validateItem(intItem, "abc")).toBe("请输入有效数字");
    expect(validateItem(intItem, "1.5")).toBe("请输入整数");
    expect(validateItem(intItem, "0")).toBe("取值范围为 1~1000");
    expect(validateItem(intItem, "1001")).toBe("取值范围为 1~1000");
    expect(validateItem(intItem, "1")).toBeNull();
    expect(validateItem(intItem, "1000")).toBeNull();
    expect(validateItem(intItem, " 42 ")).toBeNull();

    const floatItem = item({
      key: "qq_min_interval",
      kind: "float",
      value: 0.21,
      default: 0.21,
      minimum: 0,
      maximum: 60,
    });
    expect(validateItem(floatItem, "0.5")).toBeNull();
    expect(validateItem(floatItem, "60.1")).toBe("取值范围为 0~60");
    expect(validateItem(floatItem, "-0.1")).toBe("取值范围为 0~60");
    expect(validateItem(floatItem, "NaN")).toBe("请输入有效数字");
  });

  test("文本长度上限与枚举校验", () => {
    const rpName = item({ key: "rp_name", kind: "str", value: "QBotMessager", default: "QBotMessager", minimum: null, maximum: null });
    expect(maxLengthForItem(rpName)).toBe(128);
    expect(validateItem(rpName, "x".repeat(128))).toBeNull();
    expect(validateItem(rpName, "x".repeat(129))).toBe("不能超过 128 个字符");

    const proxies = item({ key: "trusted_proxies", kind: "str", value: "", default: "", minimum: null, maximum: null });
    expect(maxLengthForItem(proxies)).toBe(2048);
    expect(validateItem(proxies, "x".repeat(2049))).toBe("不能超过 2048 个字符");

    const select = item({ key: "smtp_security", kind: "select", value: "starttls", default: "starttls", minimum: null, maximum: null, options: ["starttls", "ssl", "none"] });
    expect(validateItem(select, "starttls")).toBeNull();
    expect(validateItem(select, "plain")).toBe("请选择有效选项");

    const password = item({ key: "smtp_password", kind: "str", value: "", default: "", minimum: null, maximum: null, secret: true, has_value: false });
    expect(validateItem(password, "")).toBeNull();
    expect(validateItem(password, "x".repeat(513))).toBe("不能超过 512 个字符");
  });

  test("只校验脏字段，未改动的旧值不阻塞保存", () => {
    const legacy = item({ key: "qq_qps", value: 5000, default: 5, minimum: 1, maximum: 1000 });
    const changed = item({ key: "push_queue_max", value: 200, default: 200, minimum: 1, maximum: 1000000 });
    const draft = { qq_qps: "5000", push_queue_max: "0" };
    expect(
      validateDirtyItems([legacy, changed], draft),
    ).toEqual({ push_queue_max: "取值范围为 1~1000000" });
  });
});

describe("例外徽标", () => {
  test("默认项不显示徽标，来源环境变量与自定义值显示对应状态", () => {
    const base = item();
    expect(itemBadgeState(base, "5")).toEqual({
      environment: false,
      customized: false,
      unsaved: false,
    });

    const env = item({ source: "environment", value: 9, default: 5 });
    expect(itemBadgeState(env, "9")).toEqual({
      environment: true,
      customized: true,
      unsaved: false,
    });
    expect(itemBadgeState(env, "10")).toEqual({
      environment: true,
      customized: true,
      unsaved: true,
    });

    const secret = item({
      key: "smtp_password",
      kind: "str",
      value: "",
      default: "",
      minimum: null,
      maximum: null,
      secret: true,
      has_value: true,
      source: "database",
    });
    expect(itemBadgeState(secret, "")).toEqual({
      environment: false,
      customized: true,
      unsaved: false,
    });
    expect(itemBadgeState(secret, "new-pass")).toEqual({
      environment: false,
      customized: true,
      unsaved: true,
    });

    const unsavedBool = item({ key: "trust_proxy", kind: "bool", value: false, default: false });
    expect(isItemDirty(unsavedBool, true)).toBe(true);
    expect(itemBadgeState(unsavedBool, true)).toEqual({
      environment: false,
      customized: false,
      unsaved: true,
    });
  });
});

describe("小节与搜索", () => {
  test("邮件服务与数据保留按 section 顺序分组，普通分类无小节标题", () => {
    const mail = group("邮件服务", [
      item({ key: "smtp_host", section: "SMTP 连接" }),
      item({ key: "smtp_port", section: "SMTP 连接" }),
      item({ key: "email_code_ttl_minutes", section: "验证码与发码限制" }),
    ]);
    expect(
      groupItemsBySection(mail.items).map((section) => ({
        title: section.title,
        keys: section.items.map((entry) => entry.key),
      })),
    ).toEqual([
      { title: "SMTP 连接", keys: ["smtp_host", "smtp_port"] },
      { title: "验证码与发码限制", keys: ["email_code_ttl_minutes"] },
    ]);

    const site = group("站点与访问", [item({ key: "app_name" }), item({ key: "timezone" })]);
    expect(groupItemsBySection(site.items)).toEqual([
      { title: "", items: site.items },
    ]);
  });

  test("跨分类搜索匹配名称、key 与说明并排除只读分类", () => {
    const groups = [
      group("站点与访问", [
        item({ key: "app_name", label: "应用名称", description: "浏览器标题与侧栏展示" }),
      ]),
      group("账号与安全", [
        item({ key: "cookie_name", label: "会话 Cookie 名称", description: "修改后旧 Cookie 失效" }),
      ]),
      group("推送队列", [
        item({ key: "push_queue_max", label: "全局积压上限", description: "待处理推送任务上限" }),
      ]),
      group("启动与部署", [
        item({ key: "app_mode", label: "应用模式", description: "启动模式" }),
      ]),
    ];
    expect(searchSettings(groups, "  ")).toEqual([]);
    expect(searchSettings(groups, "cookie_name")).toMatchObject([
      { slug: "account", categoryName: "账号与安全", item: { key: "cookie_name" } },
    ]);
    expect(searchSettings(groups, "积压").map((result) => result.item.key)).toEqual([
      "push_queue_max",
    ]);
    expect(searchSettings(groups, "COOKIE").map((result) => result.item.key)).toEqual([
      "cookie_name",
    ]);
    expect(searchSettings(groups, "启动模式")).toEqual([]);
    const multi = searchSettings(groups, "推");
    expect(multi.map((result) => result.slug)).toEqual(["queue"]);
  });

  test("空搜索回到原分类，非空搜索进入结果面板", () => {
    expect(resolvePanel("qq", "")).toEqual({ mode: "category", slug: "qq" });
    expect(resolvePanel("qq", "   ")).toEqual({ mode: "category", slug: "qq" });
    expect(resolvePanel("qq", "积压")).toEqual({ mode: "search", query: "积压" });
  });
});

describe("只读启动信息", () => {
  const deployment = {
    app_mode: "worker",
    worker_shards: 4,
    worker_shard_indices: [1, 3],
    http_port: 3000,
    worker_health_bind: "127.0.0.1:9090",
    actix_workers: 2,
    static_dir: "/app/web",
    db_pool_size: 10,
    db_max_overflow: 20,
    db_pool_timeout: 10,
    qq_allowed_hosts: ["api.bot.qq.com", "qq.example.com"],
    mysql_configured: true,
    app_secret_key_configured: false,
    plaintext_secrets: true,
    bootstrap_admin_configured: true,
  };

  test("中文标签展示运行值、列表与配置状态", () => {
    const rows = deploymentRows(deployment);
    const byLabel = Object.fromEntries(rows.map((row) => [row.label, row]));
    expect(byLabel["运行模式"].value).toBe("仅 worker");
    expect(byLabel["本进程分片序号"].value).toBe("1, 3");
    expect(byLabel["worker 健康探针地址"].value).toBe("127.0.0.1:9090");
    expect(byLabel["QQ 接口主机白名单"].tags).toEqual([
      "api.bot.qq.com",
      "qq.example.com",
    ]);
    expect(byLabel["数据库连接"].value).toBe("已配置");
    expect(byLabel["加密主密钥"].value).toBe("未配置");
    expect(byLabel["敏感字段存储"].value).toBe("明文模式");
    expect(byLabel["初始管理员"].value).toBe("已配置");
    expect(deploymentRows({ ...deployment, plaintext_secrets: false }).find((row) => row.label === "敏感字段存储").value).toBe("加密存储");
    expect(deploymentRows({ ...deployment, worker_health_bind: null }).find((row) => row.label === "worker 健康探针地址").value).toContain("未单独配置");
  });

  test("只读区只输出白名单字段，忽略混入的敏感值", () => {
    const rows = deploymentRows({
      ...deployment,
      mysql_url: "mysql://user:secret-pass@db/qbot",
      app_secret_key: "secret-key",
      bootstrap_admin_email: "admin@example.com",
      bootstrap_admin_password: "secret-password",
    });
    const text = JSON.stringify(rows);
    for (const secret of [
      "mysql://",
      "secret-pass",
      "secret-key",
      "admin@example.com",
      "secret-password",
      "mysql_url",
      "app_secret_key",
    ]) {
      expect(text).not.toContain(secret);
    }
  });
});
