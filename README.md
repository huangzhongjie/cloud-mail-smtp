# Cloud Mail for Cloudflare 桥接

用 Rust 编写的 **IMAP / SMTP 桥接程序**：让 Thunderbird、Foxmail、Apple Mail（macOS / iOS）、Geary、Evolution 等标准邮件客户端，
通过常规的 IMAP + SMTP 协议使用部署在 Cloudflare Workers 上的 [cloud-mail](https://github.com/maillab/cloud-mail)。

<!-- PROJECT SHIELDS -->

[![Contributors][contributors-shield]][contributors-url]
[![Forks][forks-shield]][forks-url]
[![Stargazers][stars-shield]][stars-url]
[![Issues][issues-shield]][issues-url]
[![MIT License][license-shield]][license-url]
[![Release][release-shield]][release-url]


## 目录

- [工作方式](#工作方式)
- [上手指南](#上手指南)
  - [开发前的配置要求](#开发前的配置要求)
  - [安装步骤](#安装步骤)
    - [方式一：下载 Release 二进制（推荐）](#方式一下载-release-二进制推荐)
    - [方式二：Docker](#方式二docker)
    - [方式三：从源码构建](#方式三从源码构建)
  - [配置](#配置)
    - [配置项](#配置项)
    - [最小可用配置](#最小可用配置)
    - [默认监听端口](#默认监听端口)
  - [登录与邮箱文件夹](#登录与邮箱文件夹)
    - [两种模式](#两种模式)
- [部署](#部署)
  - [systemd](#systemd)
  - [Docker](#docker)
  - [可选：Fly.io](#可选flyio)
  - [TLS 与 DNS](#tls-与-dns)
    - [用宝塔面板申请证书](#用宝塔面板申请证书)
    - [用 nginx 反代（TLS 终止在 nginx）](#用-nginx-反代tls-终止在-nginx)
- [不支持的能力](#不支持的能力)
- [作者](#作者)

---

## 工作方式

```text
+-----------------+  IMAP 993 / SMTP 465/587   +------------------+   HTTPS /api/*   +------------------------+
|  Mail clients   | -------------------------> |  cloud-mail-smtp | ---------------> |  cloud-mail (Workers)  |
|  Thunderbird    | <------------------------- |  (this program)  | <--------------- |  D1 / KV / R2          |
+-----------------+                            +------------------+                  +------------------------+
```

## 上手指南

### 开发前的配置要求

1. 一个已部署的 [cloud-mail](https://github.com/maillab/cloud-mail) 站点（Cloudflare Workers + D1 + KV + R2），
   以及可登录的 cloud-mail 账号（邮箱 + 密码）
2. 一台能运行本程序的机器（本机 / VPS / 树莓派 / Docker / Fly.io），并能放行监听端口
3. 公网使用时还需要：
   - 指向运行主机的域名（如 `imap.example.com`、`smtp.example.com`）
   - 覆盖这两个域名的 TLS 证书（Let's Encrypt 即可）
4. 从源码构建需要 Rust 1.75+
5. **不需要** cloud-mail 的 API Key：IMAP / SMTP 登录密码就是 cloud-mail 登录密码

项目特性：

- **账号透传**：客户端直接用 cloud-mail 账号邮箱 + 密码登录，不再单独设置桥接账号
- **单邮箱 / 多邮箱文件夹**：用户名 `user@example.com*` 只登录该单个邮箱；`user@example.com` 则按“文件夹”展示账号下的全部邮箱
- **回收站与自定义文件夹**：对齐新版 cloud-mail 的回收站（恢复、彻底删除）与自定义文件夹（增删改查、移动邮件），支持中文名称与跨收发件文件夹
- **下载即用**：单文件静态二进制（musl），无运行时依赖；同包附带 `config.env.example`配置文件
- **协议完整**：IMAP4rev1（`FETCH` / `SEARCH` / `STORE` / `EXPUNGE` / `IDLE`）+ SMTP（465 隐式 TLS、587 STARTTLS）
- **不绕过 cloud-mail 限制**：发信走 `/api/email/send`，复用权限、发件次数、站内 / Cloudflare Email Sending / Resend 渠道

### 安装步骤

#### 方式一：下载 Release 二进制（推荐）

从 GitHub Releases 下载压缩包，解压后得到 `cloud-mail-smtp` 和 `config.env.example`：

> 校验：`curl -LO $BASE/SHA256SUMS && sha256sum -c SHA256SUMS --ignore-missing`

#### 方式二：Docker

```bash
git clone https://github.com/lhl77/cloud-mail-smtp.git && cd cloud-mail-smtp
cp config.env.example config.env && vi config.env

docker build -t cloud-mail-smtp:local .
docker run -d --name cloud-mail-smtp --restart unless-stopped \
  --env-file config.env \
  -v /etc/letsencrypt:/certs:ro \
  -p 993:993 -p 465:465 -p 587:587 \
  cloud-mail-smtp:local --no-config
```

#### 方式三：从源码构建

需要 Rust 1.75+：

```bash
cargo build --release            # 产物 target/release/cloud-mail-smtp
./scripts/build-dist.sh          # 用 podman/docker 构建静态 musl 版到 dist/
```

### 配置

配置来源优先级（高 → 低）：

1. 进程已有的环境变量（文件不会覆盖已有变量）
2. 命令行指定的配置文件：`-c / --config <文件>`（必须存在，否则报错退出）
3. 当前目录下的 `config.env`（默认必须存在，否则报错退出）

> 如果确实不用任何配置文件（Docker `--env-file`、systemd `EnvironmentFile`、Fly secrets 等纯环境变量部署），
> 加 `--no-config` 跳过文件检查。

命令行用法：

```text
cloud-mail-smtp [-c, --config <FILE>] [--no-config] [-V, --version] [-h, --help]
```

`config.env` 为 `KEY=VALUE` 文本，支持 `#` 注释、空行、`export ` 前缀与引号包裹。

> 找不到配置文件、或任一监听端口无法绑定（被占用 / 无权限），程序都会**直接报错并以退出码 1 退出**。
> 启动时会先绑定全部监听端口，不会带着“部分监听”继续跑。

#### 配置项

登录账号不在配置文件里：客户端直接使用 cloud-mail 账号邮箱 + 密码（见 [登录与邮箱文件夹](#登录与邮箱文件夹)）。

| 变量 | 必填 | 说明 |
| --- | --- | --- |
| `CLOUD_MAIL_BASE_URL` | 是 | cloud-mail 站点地址，如 `https://mail.example.com` |
| `DEFAULT_FROM` |  | `From` 不是用户账号时的回退账号（单邮箱模式固定用该邮箱） |
| `BRIDGE_DOMAIN` |  | 通用域名：生成缺失 `Message-ID`；默认取站点主机名，也是 `IMAP_DOMAIN` / `SMTP_DOMAIN` 的默认值 |
| `IMAP_DOMAIN` |  | IMAP 对外域名（问候语 `* OK ... <域名> IMAP4rev1` 中自称的主机名）；默认 = `BRIDGE_DOMAIN` |
| `SMTP_DOMAIN` |  | SMTP 对外域名（`220 <域名> ESMTP` Banner 与 `EHLO` 回应首行）；默认 = `BRIDGE_DOMAIN` |
| `IMAP_ADDR` |  | IMAP 监听，默认 `:993`；有证书时为隐式 TLS，否则明文；置空禁用 |
| `SMTP_ADDR` |  | SMTP 监听，默认 `:465`，同上 |
| `SUBMISSION_ADDR` |  | 提交端口，默认 `:587`，始终为「明文 + STARTTLS（有证书时）」；置空禁用 |
| `IMAP_PLAIN_ADDR` / `SMTP_PLAIN_ADDR` |  | 额外的明文监听（带 STARTTLS 能力），用于 Fly.io / 反代等场景 |
| `TLS_CERT` / `TLS_KEY` |  | PEM 证书与私钥路径；不填则所有监听为明文 |
| `POLL_INTERVAL` |  | 轮询 cloud-mail 新邮件的间隔，默认 `60s`（内部最小 5s）；若 D1 配额紧张可调到 `2m`～`5m` |
| `FULL_SYNC_INTERVAL` |  | 全量同步间隔，默认 `24h`：到期后**大文件夹也整表重拉**（保证网页端删除 / 旧邮件标志变化都同步）；`0` 关闭；支持 `s/m/h/d` |
| `MAX_MESSAGE_SIZE` |  | 单封邮件上限，默认 25MB |
| `R2_DOMAIN` |  | 附件直链域名；不填自动读取 `/api/setting/websiteConfig` 的 `r2Domain` |
| `RUST_LOG` |  | 日志级别，默认 `info`。日志格式为 `HH:MM:SS LEVEL 消息`（本地时间，无 emoji）；仅在交互式终端输出 ANSI 颜色，重定向 / docker / systemd 下为纯文本 |

#### 最小可用配置

```ini
CLOUD_MAIL_BASE_URL=https://mail.example.com
BRIDGE_DOMAIN=mail.example.com
```

（登录用 cloud-mail 账号；其余均为可选）

#### 默认监听端口

不做任何 `*_ADDR` 配置时，程序会占用以下 3 个端口（均绑定 `0.0.0.0`）：

| 变量 | 默认值 | 绑定地址 | 协议 |
| --- | --- | --- | --- |
| `IMAP_ADDR` | `:993` | `0.0.0.0:993` | 未配证书：明文 IMAP；配了 `TLS_CERT` / `TLS_KEY`：隐式 TLS |
| `SMTP_ADDR` | `:465` | `0.0.0.0:465` | 同上（SMTP） |
| `SUBMISSION_ADDR` | `:587` | `0.0.0.0:587` | 始终明文；配了证书时支持 `STARTTLS` |

`IMAP_PLAIN_ADDR` / `SMTP_PLAIN_ADDR` 默认不设置，不占端口（需要时再显式配置）。
把某个变量置空（如 `SMTP_ADDR=`）即可禁用对应监听。程序无 HTTP 管理端口 / 指标端口，也不发起任何入站以外的连接。

**端口被占用时（如 993 / 465 / 587 已被其他服务监听）程序会报错并退出**，例如：

```text
启动失败: 监听 0.0.0.0:993 失败: Address already in use (os error 98)（端口可能已被占用；……）
```

排查：`ss -lntp | grep -E ':(993|465|587)\b'`，释放占用进程或修改对应 `*_ADDR` / 将其置空。

### 登录与邮箱文件夹

IMAP / SMTP 的认证直接透传给 cloud-mail（`POST /api/login`）：

| 项 | 值 |
| --- | --- |
| 用户名 | cloud-mail 登录邮箱，如 `admin@example.com`；末尾加 `*` 为单邮箱模式 |
| 密码 | cloud-mail 登录密码 |

用户名格式会校验：必须是一个合法邮箱（`local@domain`，域名至少含 `.`），最多一个 `*` 且只能在末尾。

#### 两种模式

| 登录名 | 模式 | 文件夹 |
| --- | --- | --- |
| `admin@example.com*` | 单邮箱 | `INBOX`、`Sent`（仅该邮箱的默认邮箱） |
| `admin@example.com` | 多邮箱（文件夹） | `INBOX`、`Sent`（全部邮箱聚合）、`Trash`（带 `\Trash` 属性）、`Starred`（带 `\Flagged` 属性）<br>`admin@example.com`、`Sent:admin@example.com`<br>`alias@example.com`、`Sent:alias@example.com` …每个邮箱一组<br>以及该用户的全部自定义文件夹 |

> 回收站接口、星标列表和自定义文件夹在 cloud-mail 中都是**用户级、跨邮箱**数据（回收站接口不支持按 `accountId` 过滤）。
> 为避免单邮箱登录时混入其他邮箱的数据，`user@example.com*` 只暴露该邮箱的默认 `INBOX` / `Sent`。

#### 星标（Starred）行为

- `Starred` 是虚拟视图而非上游自定义文件夹：数据源为 `/api/star/list`，只列出未进回收站（`isDel=0`）且已加星的邮件；跨账号、跨收/发件类型，也可同时出现在原邮箱里。
- 双向同步：
  - 客户端 → 网页：在任何邮箱用 `STORE ±FLAGS (\Flagged)` 会调用 `/api/star/add`、`/api/star/cancel` 立即写回上游。
  - 网页 → 客户端：由于上游 `/email/latest` 只返回 `emailId/accountId/userId` 不含 `isStar`，桥接在每次后台轮询和按需同步（5 秒节流）时额外拉取完整的 `/api/star/list` 星标集合，对齐所有已缓存邮箱里的 `is_star` 与 `Starred` 视图成员；有变化时唤醒 IDLE 推送 `FETCH (FLAGS ...)`，NOOP 也会先拉最新状态再执行 `sync_view`（而不是只看 EXISTS 数量）。
- 上游星标接口只接受单封 `emailId`，桥接对多封 `STORE` 循环调用并逐条更新本地缓存。
- `Starred` 不支持作为 `MOVE` 源或目标（避免把“打标签”误当“移目录”导致源邮件丢失/状态错乱），也不允许 `RENAME`/`DELETE`；在其中执行普通 `EXPUNGE` 会将邮件软删进回收站。
- 单邮箱 `邮箱*` 模式不暴露跨邮箱聚合的 `Starred`（与 `Trash` 一致），多邮箱模式默认暴露。

### 回收站与自定义文件夹行为

| IMAP 操作 | 桥接行为 |
| --- | --- |
| `SELECT "Trash"` / `STATUS "Trash"` | 请求 `/api/email/list?folder=trash`（对应上游 `isDel=2`），包含全部邮箱和原自定义文件夹中已删除的收发件，使用 `(createTime, emailId)` 复合游标翻页 |
| 普通邮件 `MOVE` 到 `Trash` | 调用 `DELETE /api/email/delete`（软删进回收站，`isDel: 0 → 2`） |
| 普通邮件 `STORE +FLAGS (\Deleted)` + `EXPUNGE` / `CLOSE` | 同上，软删进回收站 |
| `Trash` 内 `EXPUNGE` / `CLOSE`（或 `UID EXPUNGE`） | 调用 `DELETE /api/email/trashDelete`；是否物理删除邮件记录由上游“同步删除（syncDelete）”设置决定 |
| `Trash` 中 `MOVE` 到自定义文件夹 | 先调用 `PUT /api/email/restore` 恢复（`isDel: 2 → 0`），再调用 `PUT /api/email/move` 放入目标文件夹 |
| `Trash` 中 `MOVE` 到 `INBOX` / `Sent` / 邮箱文件夹 | 调用 `/restore` 并按 `folderId=0` 移出原自定义文件夹；cloud-mail 保留邮件原有收发件类型与账号，因此仍回到其原生 `INBOX` 或 `Sent` |
| `MOVE` / `UID MOVE` 响应与 `COPYUID` | 成功移动后返回 `[COPYUID <UIDVALIDITY> <源UID> <目标UID>]`（移动失败的条目不出现在映射中），便于支持 UIDPLUS 的客户端（如 Flectar Mail）直接定位目标邮件 |
| `MOVE` 普通邮件 ↔ 自定义文件夹 | 调用 `PUT /api/email/move`（单次自动按上游上限 95 封分批）；自定义文件夹列表不按 `accountId` 或 `type` 过滤，可同时收纳收件事和发件事 |
| 自定义文件夹 `MOVE` 到 `INBOX` / `Sent` | 通过 `folderId=0` 移出自定义文件夹，邮件回到各自原生默认邮箱 |
| 默认邮箱之间直接 `MOVE`（如 `INBOX` → `Sent`） | 返回 `NO`：上游不改变邮件的 `type` / `accountId`，不会伪装移动成功 |
| `CREATE` / `RENAME` / `DELETE` 自定义文件夹 | 分别映射 `POST /api/folder/add`、`PUT /api/folder/update`、`DELETE /api/folder/delete`；网页端增删改也会在 `LIST` / `SELECT` / 轮询时同步 |
| 删除自定义文件夹后的邮件 | 与上游网页端一致：邮件**不会删除**，而是回到 `folderId=0` 的原默认邮箱。按 IMAP 规则，不能 `DELETE` 当前正 `SELECT` 的邮箱（请先 `SELECT` 其他邮箱） |
| `COPY` / `UID COPY` | 返回 `NO [UNSUPPORTED]`：上游没有复制接口，桥接拒绝执行，且绝不修改源邮件 |

命名与编码约定：

- 自定义文件夹默认以其 cloud-mail 名称出现在 `LIST` 中；若名称与 `INBOX` / `Sent` / `Trash` / `Starred` / 邮箱虚拟文件夹不区分大小写地重名，会自动映射到 `Folders/<原名>` 下，保证内置邮箱不被遮蔽。
- 自定义文件夹名称中的 `/` 会按 IMAP 层级分隔符展示；只有子文件夹的父路径会显示为 `\Noselect \HasChildren`。
- 中文、emoji 等名称按 RFC 3501 modified UTF-7 编解码；名称长度上限与上游一致（去首尾空白后 1～50 个字符）。
- 新版 cloud-mail 的列表接口只返回摘要字段，桥接在需要正文、附件或完整头部时通过 `/api/email/message` 按需拉取完整邮件。

IMAP UID 与能力约定：

- 每个文件夹内的 IMAP UID 由桥接独立分配且**严格单调递增**（不直接拿上游 `emailId` 当 UID）：已留在文件夹中的邮件保持原 UID；新进入或移出后再回来的邮件分配更大的新 UID，`UIDNEXT` 永不倒退。
- 每次桥接进程启动会生成新的 `UIDVALIDITY`，因此重启桥接后客户端会自动重建该文件夹的 UID 映射。
- `CAPABILITY` 声明 `UIDPLUS`、`MOVE`、`SPECIAL-USE`：支持 `UID EXPUNGE`（只清除指定且已标记 `\Deleted` 的邮件，不会误删其他已标删邮件），因此 Flectar Mail 等要求安全删除的客户端可在回收站单独永久删除邮件。
- 支持通过 `/api/email/read` 的 `unread` 字段标记未读（`STORE -FLAGS \Seen`），上游接口本身只对收件类型记录未读状态。

> 注意：若 cloud-mail 后台开启了「登录人机验证（Turnstile）」，`/api/login` 需要 `token`，
> 桥接程序无法代为完成，这种站点需先关闭登录验证。

---

## 部署

### systemd 例

`/etc/systemd/system/cloud-mail-smtp.service`：

```ini
[Unit]
Description=cloud-mail IMAP/SMTP bridge
After=network-online.target
Wants=network-online.target

[Service]
EnvironmentFile=/<PATH>/config.env
ExecStart=/PATH/cloud-mail-smtp
Restart=always
RestartSec=5
User=root
AmbientCapabilities=CAP_NET_BIND_SERVICE

[Install]
WantedBy=multi-user.target
```
---

## 不支持的能力

以下能力桥接**不假装支持**（不做本地抵销、不落盘），对应指令直接失败或按说明处理：

| 能力 | 对应操作 | 实际行为 |
| --- | --- | --- |
| `\Answered`（已回复） | `STORE +FLAGS (\Answered)`、`STORE FLAGS (... \Answered ...)` | 返回 `NO [UNSUPPORTED] cloud-mail does not support \Answered`；`SEARCH ANSWERED` 始终无匹配 |
| 草稿箱（网页端 `Drafts` / `\Drafts`） | `Drafts` 邮箱、`\Drafts` 属性、`APPEND` 上传草稿、上游草稿同步 | 上游网页端草稿只保存在浏览器的本地 IndexedDB，服务端没有草稿表和保存草稿接口，因此桥接既不提供虚假的 `Drafts` 目录，`APPEND` 也返回 `NO`（可在客户端本地草稿箱保存草稿） |
| 自定义标签 / 关键词 | `STORE +FLAGS ($label)` | 忽略（不保存、不回显） |
| `COPY` | `COPY` / `UID COPY` | 返回 `NO [UNSUPPORTED]`；上游无复制接口，请使用 `MOVE` |
| `\Recent` | `SELECT` / `STATUS` 的 `RECENT` | 恒为 `0` |
| `CONDSTORE` / `QRESYNC` | — | 不支持 |

### 本地测试

```bash
cargo test

# 终端 1：启动模拟新版 cloud-mail（含回收站与自定义文件夹）
python3 dev/cm_mock.py 8899

# 终端 2：以纯环境变量启动桥接并运行端到端测试
CLOUD_MAIL_BASE_URL=http://127.0.0.1:8899 \
IMAP_ADDR=127.0.0.1:1143 SMTP_ADDR=127.0.0.1:1250 SUBMISSION_ADDR=127.0.0.1:1587 \
POLL_INTERVAL=3s cargo run -- --no-config

python3 dev/e2e_test.py 1143 1250
```

---

## 作者

lhl77
- Blog: [https://blog.lhl.one](https://blog.lhl.one)
- GitHub: [@lhl77](https://github.com/lhl77)
- 项目地址: [lhl77/cloud-mail-smtp](https://github.com/lhl77/cloud-mail-smtp)

您也可以在[贡献者名单](https://github.com/lhl77/cloud-mail-smtp/graphs/contributors)中参看所有参与该项目的开发者。


<!-- links -->

[contributors-shield]: https://img.shields.io/github/contributors/lhl77/cloud-mail-smtp.svg?style=flat-square
[contributors-url]: https://github.com/lhl77/cloud-mail-smtp/graphs/contributors
[forks-shield]: https://img.shields.io/github/forks/lhl77/cloud-mail-smtp.svg?style=flat-square
[forks-url]: https://github.com/lhl77/cloud-mail-smtp/network/members
[stars-shield]: https://img.shields.io/github/stars/lhl77/cloud-mail-smtp.svg?style=flat-square
[stars-url]: https://github.com/lhl77/cloud-mail-smtp/stargazers
[issues-shield]: https://img.shields.io/github/issues/lhl77/cloud-mail-smtp.svg?style=flat-square
[issues-url]: https://github.com/lhl77/cloud-mail-smtp/issues
[license-shield]: https://img.shields.io/badge/license-MIT-blue.svg?style=flat-square
[license-url]: https://github.com/lhl77/cloud-mail-smtp#版权说明
[release-shield]: https://img.shields.io/github/v/release/lhl77/cloud-mail-smtp.svg?style=flat-square
[release-url]: https://github.com/lhl77/cloud-mail-smtp/releases
