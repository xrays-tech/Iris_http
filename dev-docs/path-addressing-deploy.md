# Iris HTTP — OpenStack 子目录寻址部署指南

适用于 `addressing: path` 的 OpenStack 站点。该模式把实例名（或 UUID）和目标端口放进 URL **路径第一段**，只要求 DNS 存在**精确的 `base_domain`**，不要求 `*.base_domain` 泛解析。

```text
http(s)://{base_domain}/{instance_name|instance_uuid}_{port}/...
```

典型场景：域名服务商不支持二级域名下的泛解析，或希望所有实例共用同一个证书与同一个 DNS 记录。

> 默认行为仍是 `addressing: subdomain`（`{instance}-{port}.{base_domain}`）。两种模式按站点选择，不能在同一站点上同时启用。字段定义见 [`config.md`](config.md) §3、§8；实现与契约见 [`design.md`](design.md) 和 [`plan/02-contracts.md`](plan/02-contracts.md)。

## 1. URL 与上游路径约定

| 客户端请求 | 转发到上游的路径 |
|---|---|
| `http://rent.do.top/INS001_8080` | `/` |
| `http://rent.do.top/INS001_8080/` | `/` |
| `http://rent.do.top/INS001_8080/api/v1` | `/api/v1` |
| `http://rent.do.top/INS001_8080/api/v1?x=1&y=two` | `/api/v1?x=1&y=two` |
| `http://rent.do.top/8-4-4-4-12_8080/health` | `/health` |

规则：

- Host 必须**精确等于**站点 `base_domain`；`INS001-8080.rent.do.top` 这类通配 Host 在 path 站点上不匹配，返回 **404**。
- 第一段必须是 `{instance}_{port}`。实例标签允许字母、数字、`.`、`_`、`-`，且首尾必须是字母或数字；端口为 `1..=65535`。
- 实例与端口在**最后一个 `_`** 处分割，因此 UUID（含 `-`）和含下划线的实例名均可使用。
- 前缀必须原样出现，不能使用百分号编码绕过（例如 `INS%5F8080` 不匹配）。
- 前缀缺失、首段为空、端口非法或实例标签非法 → **404**。
- 前缀会被剥离；其余路径与查询串原样转发。`/INS001_8080` 与 `/INS001_8080/` 都映射到上游 `/`。
- Iris **只改写路径**；转发给上游的 `Host` 保持客户端请求的 `base_domain`（不会改成 `{instance}`）。若实例应用依赖实例级 Host 做虚拟主机，需要在应用侧或前置代理侧适配。
- 实例解析仍走 OpenStack 发现链路；实例在 Nova 全局查询中不存在 → **404**，其他上游/认证错误 → **502**。
- 防火墙仍按 `{instance}` 与 `{port}` 检查；未开放端口、未命中白名单、命中黑名单、无 role 文件 → **403**。

## 2. 前置条件

1. **DNS**：为 `base_domain` 配置精确记录即可（A、AAAA 或 CNAME），无需 `*.base_domain`。
2. **OpenStack 环境文件**：`<config-root>/openstack/<env>.yaml`，包含 Keystone/Nova 与认证配置；站点通过 `openstack_env` 引用。
3. **防火墙目录**：`firewall_dir` 必填且目录必须存在；目录内按实例名或 UUID 放置 `<instance>.role`。
4. **TLS 证书（仅 HTTPS）**：`cert_file`/`key_file` 必须能通过 SNI `base_domain` 的校验；**精确域名证书即可，不需要通配证书**。`cert_file` 可为 fullchain PEM（leaf 在前，中间证书随后），代理会发送整条链；`key_file` 必须为 PKCS#8（`BEGIN PRIVATE KEY`）。
5. **实例侧服务**：实例安全组/系统防火墙需允许 Iris 访问目标 `{port}`；Iris 只负责 HTTP 反向代理，不建立 SSH 隧道。

## 3. 站点配置

### 3.1 HTTP

`/etc/iris/sites/rent-path.yaml`：

```yaml
name: rent-path
mode: openstack
base_domain: rent.do.top
addressing: path
http: true
https: false
firewall_dir: /etc/iris/firewall/rent-path
openstack_env: prod
```

### 3.2 HTTPS

```yaml
name: rent-path
mode: openstack
base_domain: rent.do.top
addressing: path
http: true                 # 如只允许 HTTPS，可设为 false（明文请求返回 404）
https: true
cert_file: /etc/iris/certs/rent.do.top.crt
key_file: /etc/iris/certs/rent.do.top.key
firewall_dir: /etc/iris/firewall/rent-path
openstack_env: prod
```

证书要求：

- 证书 SAN/CN 覆盖 `rent.do.top`；`addressing: path` 不需要 `*.rent.do.top`。
- `cert_file` 推荐使用 fullchain PEM：第一张为 `rent.do.top` 站点证书，其余按顺序为中间证书（根证书可选）；Iris 会发送整条链，单证书文件行为不变。
- `key_file` 必须为 PKCS#8（`BEGIN PRIVATE KEY`），不支持 PKCS#1（`BEGIN RSA PRIVATE KEY`）。
- 如同时保留 subdomain 站点，则该站点仍需自己的通配证书；两种模式可在不同 `base_domain` 上并存。
- 同一 `base_domain` 不能同时配置 path 与 subdomain 两个站点；配置校验会拒绝重复/重叠的 `base_domain`。

### 3.3 环境文件

`/etc/iris/openstack/prod.yaml`（示例，字段见 `config.md` §4.1）：

```yaml
timeout_secs: 5
cache_ttl_secs: 86400
auth:
  api_url: https://keystone.example.com:5000/v3
  approach: application_credential
  application_credential_id: ${OS_APP_CRED_ID}
  application_credential_secret: ${OS_APP_CRED_SECRET}
nova:
  all_tenants: true
```

凭据通过 systemd `Environment=` 或环境文件注入，不要写进站点 YAML。

## 4. 防火墙配置

path 模式不改变防火墙语义。示例：

`/etc/iris/firewall/rent-path/INS001.role`：

```yaml
allowed_ports: [8080, 8443]
# whitelist: [10.0.0.0/8]
# blacklist: [203.0.113.7]
```

- 文件名（去掉 `.role`）必须与 URL 中的实例标识一致：实例名使用 `INS001.role`，UUID 使用 `8-4-4-4-12.role`。
- 端口必须出现在 `allowed_ports` 中；ACL 默认拒绝。
- reload 会原子替换防火墙表；单个 role 文件解析失败会拒绝整份新配置并保持旧配置。
- 推荐使用 UUID 作为对外地址（实例改名不影响 URL，且 UUID 全局稳定）；如果使用实例名，改名后必须同步更新客户端地址和 role 文件名。

## 5. TLS / SNI 行为

- `addressing: path` 的 HTTPS 站点把证书注册到 `base_domain` 的**精确 SNI**；握手时直接使用该证书。
- `addressing: subdomain` 仍注册为 `*.base_domain`，需要通配证书。
- `cert_file` 可以是 fullchain PEM：第一个证书是站点叶子证书，后续证书按 PEM 顺序作为中间证书随握手发送；根证书可包含也可省略。只含一张证书时行为与旧版一致（不发送额外链）。
- 证书轮换流程不变：替换 fullchain/私钥文件后 `systemctl reload iris`，新握手立即使用新证书与完整链；失败则保持旧证书和旧配置。私钥必须是 PKCS#8（`BEGIN PRIVATE KEY`）。
- SNI 无匹配证书 → TLS 握手失败；TLS 已建立但 Host 命中 `https: false` 的站点，或 Host 与 SNI 不属于同一站点 → HTTP **421**。

检查证书与链：

```bash
# 证书主体与 SAN
openssl s_client -connect 127.0.0.1:443 -servername rent.do.top \
  </dev/null 2>/dev/null | openssl x509 -noout -subject -ext subjectAltName

# 实际发送的证书张数（fullchain 应 >= 2；叶子 + 中间证书）
openssl s_client -connect 127.0.0.1:443 -servername rent.do.top -showcerts \
  </dev/null 2>/dev/null | grep -c 'BEGIN CERTIFICATE'
```

## 6. 前置反向代理 / CDN 注意事项

如果 Iris 前面还有 Nginx、HAProxy、云负载均衡或 CDN：

- **保留完整原始路径**，不要把 `/{instance}_{port}` 前缀改写掉；Iris 需要它做路由。
- **保留 `Host`**（或显式设置为 `base_domain`），不要改写成实例子域。
- 保留查询串；支持 `GET`/`POST`/`PUT`/`DELETE` 等原样转发及请求体流式转发。
- 健康检查应指向 Iris 的指标端口 `/healthz`，不要用 path 前缀做探活。
- 若前置代理按路径分流，必须确保 `/.../{instance}_{port}/...` 整段转发到 Iris，而不是只转发 `/`。

## 7. 上线、重载与验证

1. 写入站点/环境/防火墙/证书文件。
2. 先做配置校验（可选，取决于部署脚本）或直接 reload：
   ```bash
   systemctl reload iris
   curl -fsS http://127.0.0.1:9091/version   # config_hash 应变化
   ```
3. HTTP 验证：
   ```bash
   curl -i -H 'Host: rent.do.top' http://127.0.0.1/INS001_8080/api/v1
   # 期望上游路径 /api/v1，返回实例服务的结果
   ```
4. HTTPS 验证（SNI 必须是 base_domain）：
   ```bash
   curl -ik --resolve rent.do.top:443:127.0.0.1 \
     https://rent.do.top/INS001_8080/api/v1
   ```
5. 负向验证：
   ```bash
   curl -i -H 'Host: rent.do.top' http://127.0.0.1/                # 404
   curl -i -H 'Host: rent.do.top' http://127.0.0.1/INS001/         # 404
   curl -i -H 'Host: rent.do.top' http://127.0.0.1/INS001_0/       # 404
   curl -i -H 'Host: INS001-8080.rent.do.top' http://127.0.0.1/    # 404（path 站点不匹配通配 Host）
   curl -i -H 'Host: rent.do.top' http://127.0.0.1/INS001_9999/    # 403（端口未开放）
   ```
6. 查看指标：
   ```bash
   curl -fsS http://127.0.0.1:9091/metrics | grep -E 'config_reload_total|firewall_denied_total'
   ```

本仓库的自动化覆盖见 `scripts/e2e/13-path-addressing.sh`：前缀剥离、查询串保留、name/UUID、非法前缀、通配 Host 拒绝、防火墙 403、缺失实例 404、HTTPS 精确证书。

## 8. 迁移与回滚

### 从 subdomain 迁移到 path

1. 确认所有客户端/上游调用方可以改用新 URL；path 模式不会兼容旧的 `{instance}-{port}.base_domain` 地址。
2. 将站点 YAML 的 `addressing` 从 `subdomain` 改为 `path`，并准备精确 `base_domain` 证书。
3. `systemctl reload iris`；随后旧通配 Host 在该站点返回 404，新 path URL 生效。
4. DNS 侧的泛解析记录可以保留，也可以删除；path 模式不依赖它。

### 回滚到 subdomain

1. 改回 `addressing: subdomain`，恢复通配证书与 DNS。
2. `systemctl reload iris` 后用旧 URL 验证。
3. reload 校验失败时旧配置继续生效，修复文件后重试即可。

### 两种模式并存

- 使用不同 `base_domain`（例如 `rent.do.top` 走 path，`legacy.rent.do.top` 走 subdomain）。
- 同一 `base_domain` 不允许同时声明两种 addressing；启动/热重载校验会拒绝重复或相互重叠的 `base_domain`。

## 9. 排障

| 症状 | 排查 |
|---|---|
| 所有 path 请求 404 | Host 是否精确等于 `base_domain`；站点是否为 `addressing: path`；第一段是否含 `_` 且端口合法 |
| 通配 Host 返回 404 | 预期行为；path 站点只按精确 Host + 路径前缀路由 |
| 403 | 查 `firewall_dir/<instance>.role`：端口是否在 `allowed_ports`，客户端 IP 是否被白/黑名单拒绝 |
| 404（实例不存在） | Nova 全局查询无此实例；确认 `all_tenants`、项目/认证与实例名或 UUID |
| 502 | Keystone/Nova 认证、网络或上游服务错误；查看日志与 `config_reload_total` |
| 上游仍收到 `/{instance}_{port}` 前缀 | 确认运行的是 P19 及以后版本且 reload 成功；检查前置代理是否二次改写路径 |
| HTTPS 握手失败 | SNI 是否为 `base_domain`；证书 SAN 是否覆盖它；是否只配了通配证书而漏了精确域名 |
| TLS 建立后 421 | 请求 Host 与 SNI 指向不同站点，或站点 `https: false` |
| reload 后无变化 | 看 `config_reload_total{ok="false"}`；校验失败时旧配置仍生效，修复后重试 |

## 10. 安全提示

- URL 中的 `{instance}_{port}` **不是认证机制**，只是路由信息；必须继续依赖 OpenStack 认证、防火墙 ACL 和实例自身鉴权。
- 不要把密码、token 等敏感数据放进路径；访问日志与上游日志可能记录完整 URL。
- 对外暴露的端口仍由 `firewall_dir` 白名单控制；不要因为路径模式而放宽 `allowed_ports`。
- 建议对外使用 UUID，避免实例改名导致 URL 失效，也降低实例名枚举的信息价值。

## 11. 相关文档

- [`config.md`](config.md) — `addressing` 字段、匹配顺序与校验规则
- [`design.md`](design.md) — 路由、TLS/SNI 与 `upstream_request_filter`
- [`discovery.md`](discovery.md) — Keystone/Nova 解析、缓存、熔断、fail-open
- [`firewall.md`](firewall.md) — role 文件与 ACL 判定
- [`ops-deploy.md`](ops-deploy.md) — systemd、证书轮换、通用排障
