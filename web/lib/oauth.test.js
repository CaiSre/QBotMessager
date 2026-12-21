import { describe, expect, test } from "bun:test";

import {
  OAUTH_KEY_CHARSET_MESSAGE,
  OAUTH_KEY_LENGTH_MESSAGE,
  normalizePublicBaseUrl,
  oauthCallbackUrl,
  resolveOAuthCallbackBase,
  validateOAuthKey,
} from "./oauth.ts";

function settingsWithPublicBaseUrl(value) {
  return {
    groups: [
      {
        name: "站点与访问",
        items: [
          { key: "app_name", value: "QBotMessager" },
          { key: "public_base_url", value },
        ],
      },
    ],
  };
}

describe("normalizePublicBaseUrl", () => {
  test("去除首尾空白与全部尾部斜杠", () => {
    expect(normalizePublicBaseUrl("https://messager.example.com")).toBe(
      "https://messager.example.com",
    );
    expect(normalizePublicBaseUrl("https://messager.example.com/")).toBe(
      "https://messager.example.com",
    );
    expect(normalizePublicBaseUrl(" https://messager.example.com/// ")).toBe(
      "https://messager.example.com",
    );
    expect(normalizePublicBaseUrl("")).toBe("");
  });
});

describe("oauthCallbackUrl", () => {
  test("按 public_base_url 与标识拼接回调地址", () => {
    expect(oauthCallbackUrl("https://messager.example.com", "github")).toBe(
      "https://messager.example.com/api/auth/oauth/github/callback",
    );
  });

  test("尾部斜杠不产生双斜杠", () => {
    expect(oauthCallbackUrl("https://messager.example.com/", "gitlab")).toBe(
      "https://messager.example.com/api/auth/oauth/gitlab/callback",
    );
  });

  test("标识两端空白按提交值处理", () => {
    expect(oauthCallbackUrl("https://messager.example.com", " github ")).toBe(
      "https://messager.example.com/api/auth/oauth/github/callback",
    );
  });
});

describe("validateOAuthKey", () => {
  test("空串与合法标识不报错", () => {
    expect(validateOAuthKey("")).toBeNull();
    expect(validateOAuthKey("   ")).toBeNull();
    expect(validateOAuthKey("github")).toBeNull();
    expect(validateOAuthKey("git-hub_1")).toBeNull();
    expect(validateOAuthKey(" github ")).toBeNull();
    expect(validateOAuthKey("a".repeat(64))).toBeNull();
  });

  test("非法字符返回字符集提示", () => {
    for (const key of ["GitHub", "git hub", "git/hub", "git.hub", "github!"]) {
      expect(validateOAuthKey(key)).toBe(OAUTH_KEY_CHARSET_MESSAGE);
    }
  });

  test("超过 64 字符返回长度提示且优先于字符集校验", () => {
    expect(validateOAuthKey("a".repeat(65))).toBe(OAUTH_KEY_LENGTH_MESSAGE);
    expect(validateOAuthKey("A".repeat(65))).toBe(OAUTH_KEY_LENGTH_MESSAGE);
  });
});

describe("resolveOAuthCallbackBase", () => {
  test("设置加载中返回 loading", () => {
    expect(resolveOAuthCallbackBase({ loading: true, error: null, data: null })).toEqual({
      status: "loading",
    });
  });

  test("设置请求失败且无数据返回 error 而非未配置", () => {
    expect(
      resolveOAuthCallbackBase({ loading: false, error: "网络异常，无法连接服务", data: null }),
    ).toEqual({ status: "error" });
  });

  test("public_base_url 为空或纯空白返回 unconfigured", () => {
    expect(
      resolveOAuthCallbackBase({
        loading: false,
        error: null,
        data: settingsWithPublicBaseUrl(""),
      }),
    ).toEqual({ status: "unconfigured" });
    expect(
      resolveOAuthCallbackBase({
        loading: false,
        error: null,
        data: settingsWithPublicBaseUrl("   "),
      }),
    ).toEqual({ status: "unconfigured" });
  });

  test("public_base_url 非空返回 configured 并归一化尾斜杠", () => {
    expect(
      resolveOAuthCallbackBase({
        loading: false,
        error: null,
        data: settingsWithPublicBaseUrl("https://messager.example.com/"),
      }),
    ).toEqual({ status: "configured", origin: "https://messager.example.com" });
  });

  test("已有数据时优先展示数据，即使仍在刷新", () => {
    expect(
      resolveOAuthCallbackBase({
        loading: true,
        error: null,
        data: settingsWithPublicBaseUrl("https://messager.example.com"),
      }),
    ).toEqual({ status: "configured", origin: "https://messager.example.com" });
  });
});