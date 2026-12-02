-- 用户自定义入站插件。
--
-- 内置插件的元数据固定在代码中；本表保存管理台创建的自定义插件定义，
-- 启动与增删改后由注册表热加载，`plugins` 表继续保存启停状态。

CREATE TABLE IF NOT EXISTS custom_plugins (
  id BIGINT NOT NULL AUTO_INCREMENT,
  slug VARCHAR(64) NOT NULL,
  name VARCHAR(128) NOT NULL,
  description VARCHAR(512) NOT NULL DEFAULT '',
  enabled BOOLEAN NOT NULL DEFAULT TRUE,
  body_limit INT NULL,
  delivery_headers JSON NOT NULL,
  message_rules JSON NOT NULL,
  created_by BIGINT NOT NULL,
  created_at DATETIME NOT NULL,
  updated_at DATETIME NOT NULL,
  PRIMARY KEY (id),
  UNIQUE KEY uq_custom_plugins_slug (slug)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;
