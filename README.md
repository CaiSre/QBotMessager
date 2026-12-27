<p align="center">
  <a href="./docs/brand/icon.svg">
    <img src="./docs/message-flow.svg" width="720" alt="QBotMessager 将飞书、钉钉、企业微信格式的 Webhook 消息转换后发到 QQ 私聊、QQ 群或微信，也支持 GitHub、RustFS 和自定义 JSON 插件">
  </a>
</p>

<h1 align="center">QBotMessager</h1>

<p align="center">
  <a href="https://www.rust-lang.org/"><img alt="Rust" src="https://img.shields.io/badge/Rust-1.100-000000?logo=rust&logoColor=white"></a>
  <a href="https://actix.rs/"><img alt="Actix Web" src="https://img.shields.io/badge/Actix_Web-4-2E7D32"></a>
  <a href="https://bun.sh/"><img alt="Bun" src="https://img.shields.io/badge/Bun-1.4-000000?logo=bun&logoColor=white"></a>
  <a href="https://nextjs.org/"><img alt="Next.js" src="https://img.shields.io/badge/Next.js-16-000000?logo=nextdotjs&logoColor=white"></a>
  <a href="https://www.mysql.com/"><img alt="MySQL" src="https://img.shields.io/badge/MySQL-8.4-4479A1?logo=mysql&logoColor=white"></a>
  <a href="https://mariadb.org/"><img alt="MariaDB" src="https://img.shields.io/badge/MariaDB-11.8%2B-003545?logo=mariadb&logoColor=white"></a>
  <a href="https://docs.docker.com/compose/"><img alt="Docker Compose" src="https://img.shields.io/badge/Docker-Compose-2496ED?logo=docker&logoColor=white"></a>
  <a href="https://www.gnu.org/licenses/agpl-3.0"><img alt="License: AGPL v3" src="https://img.shields.io/badge/License-AGPL_v3-blue"></a>
</p>

<p align="center">把原本发给飞书、钉钉或企业微信机器人的 Webhook 消息，转换后推送到 <strong>QQ 私聊、QQ 群或微信</strong>。</p>

## 功能特性

- **Webhook 格式转换**支持文本、Markdown 和部分卡片消息。
- **GitHub 和 RustFS 插件**可接收构建结果、文件上传等事件通知。
- 通过**自定义插件**，从脚本发来的 JSON 中提取标题和正文。
- 支持**多目标推送**，一条通知能发给多人或多个 QQ 群。
- 配置**主备通道**后，QQ 和微信可以在发送失败时互相补位。
- 开启**微信补发**后，接收人在指定时间内私聊机器人即可触发补发。
- 在**投递记录**里查看每个目标的发送结果，只重试失败的目标。
- 支持**多用户管理**，每位用户都能独立管理自己的机器人和通道。
- 支持**密码、OAuth2 和通行密钥**三种登录方式。
- **加密保存敏感凭据**，包括 QQ 机器人的 AppSecret 和微信令牌。
- **部署简单**，推送队列与业务数据共用一个数据库，无需 Redis。

## 技术栈

| 模块 | 使用的技术 |
| --- | --- |
| 后端 | Rust 1.100、Actix Web 4、Tokio、sqlx 0.9 |
| 控制台 | Next.js 16、React 19、Tailwind CSS 4、shadcn/ui |
| 数据库 | MySQL 8.4 或 MariaDB 11.8+ |
| 推送队列 | apalis、apalis-mysql |
| 构建与部署 | Bun 1.4.5、Alpine Linux、Docker Compose |

## 在本机启动

准备好 Git、Docker Compose 和 OpenSSL。按下面的步骤从源码构建，Compose 会一起启动 MySQL。

```bash
git clone https://github.com/CaiSre/QBotMessager.git
cd QBotMessager
cp .env.example .env
```

先生成一个主密钥和两个不同的数据库密码。

```bash
openssl rand -base64 32 | tr '+/' '-_'
openssl rand -hex 24
openssl rand -hex 24
```

打开 `.env`，把下面 5 项填到对应的 `=` 后面。

| 配置项 | 填什么 |
| --- | --- |
| `APP_SECRET_KEY` | 第一条命令生成的主密钥 |
| `BOOTSTRAP_OWNER_EMAIL` | 首次登录用的邮箱，替换示例地址 |
| `BOOTSTRAP_OWNER_PASSWORD` | 首次登录用的密码，长度为 8～256 位 |
| `MYSQL_PASSWORD` | 第二条命令生成的数据库账号密码 |
| `MYSQL_ROOT_PASSWORD` | 第三条命令生成的数据库 root 密码 |

请妥善备份主密钥。丢失后，服务将无法解密数据库里保存的机器人凭据。保存 `.env` 后，运行下面的命令启动服务并查看状态。

```bash
docker compose up -d --build
docker compose ps
```

等 `db` 和 `app` 都显示 `healthy`，打开 [本机控制台](http://localhost:3000)，用刚才设置的邮箱和密码登录。

默认只有本机能访问。要在服务器上部署、使用预构建镜像或接入已有数据库，请看[部署指南](https://github.com/CaiSre/QBotMessager/wiki/Deployment)。

## 收到第一条消息

选择下面一种方式，试着给自己或测试群发一条「部署完成」。只用微信的用户可以直接跳到[用微信接收](#用微信接收)。

### 准备 QQ 机器人

QQ 私聊和 QQ 群都需要先添加机器人。

1. 登录 [QQ 开放平台](https://q.qq.com/)，选择「创建机器人」，按提示填写资料。已有机器人可以直接选用。
2. 打开机器人的「开发管理」，复制 **AppID**（机器人标识）和 **AppSecret**（密钥）。如果还没有密钥，按提示生成并立即保存，请勿公开分享。
3. 回到 QBotMessager，点击「投递中心 → 投递账号 → 新增 QQ 账号」。填写名称，把两项分别粘贴到「QQ AppID」和「AppSecret」，点击「创建」。

### 用 QQ 私聊接收

1. 在 QQ 开放平台把机器人的回调地址设为 `https://你的域名/qqbot/callback`，订阅 `FRIEND_ADD` 和 `C2C_MESSAGE_CREATE`。平台需要能从公网访问这个地址，详见[部署指南](https://github.com/CaiSre/QBotMessager/wiki/Deployment)。
2. 回到「投递中心 → 接收人」，创建接收人，选择这个机器人，点「生成绑定码」。
3. 用 QQ 扫码添加机器人。已经是好友时，按页面提示私聊机器人，例如发送 `绑定 ABCD2345`，把示例码换成你的绑定码。

### 用 QQ 群接收

添加好 QQ 机器人后，只发群消息可以跳过「接收人」，创建通道时直接填 **QQ 群 OpenID**。这是机器人识别群的标识，和聊天窗口里的群号不同。

### 用微信接收

1. 在「投递中心 → 投递账号」添加微信 iLink 账号，点「创建并扫码」，在手机上确认登录。
2. 在「接收人」创建接收人，选择刚才的微信账号并生成绑定码。用**要收消息的微信**私聊机器人，直接发送绑定码。

### 创建通道并试发

**钩子类型看发送端用什么格式，投递目标看你想在哪里收消息。** 例如，把原本发给钉钉机器人的告警改发到 QQ 群，钩子类型仍选「钉钉」。

1. 在「Webhook 通道」新建通道，钩子类型选「钉钉」，模式选「单通道」。这里只借用钉钉的消息格式，无需钉钉账号。
2. 选择刚才的投递账号，再勾选接收人或填写 QQ 群 OpenID。创建后**立即保存 Webhook Token，页面只展示一次**。
3. 进入「推送调试」，选中该通道，填入 Token，消息类型选「文本 text」，输入「部署完成」，点「发送测试消息」。

在监控系统里保留钉钉文本消息模板，将发送地址换成新通道的 Webhook 地址，并在请求头 `X-Webhook-Token` 中填入通道 Token。也可以替换下面的 `<通道 Token>`，在本机模拟这次请求。

```bash
curl http://localhost:3000/webhook/dingtalk \
  -H 'X-Webhook-Token: <通道 Token>' \
  -H 'Content-Type: application/json' \
  -d '{"msgtype":"text","text":{"content":"部署完成"}}'
```

在 QQ 私聊、QQ 群或微信里收到「部署完成」，就说明整条流程跑通了。请求成功通常只表示服务已接收消息。如果没收到，打开「投递记录」查看失败原因，或按[投递指南](https://github.com/CaiSre/QBotMessager/wiki/Delivery)排查。

## [使用文档](https://github.com/CaiSre/QBotMessager/wiki)

- [绑定 QQ、配置群推送和主备通道](https://github.com/CaiSre/QBotMessager/wiki/Delivery)
- [接入 GitHub、RustFS 和其他 Webhook](https://github.com/CaiSre/QBotMessager/wiki/Webhooks)
- [修改系统设置](https://github.com/CaiSre/QBotMessager/wiki/Settings) · [管理用户与权限](https://github.com/CaiSre/QBotMessager/wiki/Security) · [升级与回滚](https://github.com/CaiSre/QBotMessager/wiki/Upgrade)
- [API 参考](https://github.com/CaiSre/QBotMessager/wiki/API) · [系统架构](https://github.com/CaiSre/QBotMessager/wiki/Architecture) · [本地开发与测试](https://github.com/CaiSre/QBotMessager/wiki/Development)

## 社区支持

欢迎到 [LINUX DO](https://linux.do) 交流使用经验、反馈问题和建议。

## 许可证

本项目采用 [AGPL-3.0](./LICENSE) 许可证，© 2026 CaiSre。
