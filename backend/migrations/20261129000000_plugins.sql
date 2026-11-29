-- 入站接口插件安装状态。
--
-- 插件元数据由代码注册表提供，本表只保存安装与启停状态；内置插件在启动时幂等播种。

CREATE TABLE IF NOT EXISTS plugins (
  id VARCHAR(64) NOT NULL,
  source VARCHAR(16) NOT NULL DEFAULT 'builtin',
  enabled BOOLEAN NOT NULL DEFAULT TRUE,
  installed_at DATETIME NOT NULL,
  updated_at DATETIME NOT NULL,
  PRIMARY KEY (id)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;
