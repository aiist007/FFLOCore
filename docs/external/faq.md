# FFLOCore · 常见问题（FAQ）

> 面向接入方与采购方。技术细节见 [API 接入指南](api-integration-guide.md)、[安全白皮书](security-whitepaper.md)、[部署要求](deployment-requirements.md)。

---

## 产品与接入

**Q：FFLOCore 和直接调用 OpenAI / Anthropic API 有什么区别？**
A：FFLOCore 是统一网关与治理层。对开发者，调用方式几乎不变（换 base URL 和 key）；对企业，多了统一鉴权、成本归因、预算管控、限流、内容安全、审计留存与多供应商容灾——这些是直连上游所没有的。

**Q：接入需要改造现有代码吗？**
A：基本不需要。FFLOCore 原生兼容 OpenAI / Anthropic / Gemini 协议，沿用现有 SDK，只改 base URL 与 API Key 两处。详见 [API 接入指南](api-integration-guide.md)。

**Q：支持哪些协议？**
A：OpenAI Chat / Responses、Anthropic Messages、Google Gemini generateContent，外加 `GET /v1/models` 模型发现。一把 VirtualKey 通吃四协议。

**Q：支持哪些模型？我怎么知道自己能调哪些？**
A：FFLOCore 统一编排数十家国产与海外模型供应商；你能调用的具体模型由运营方为你的 key 配置。用 `GET /v1/models` 查询你实际可用的模型集。

**Q：支持流式（streaming）吗？**
A：支持。OpenAI / Anthropic 在请求体加 `"stream": true`，Gemini 用 `:streamGenerateContent?alt=sse`。详见接入指南第 5 节。

**Q：智能路由会改变我请求的模型吗？**
A：若运营方启用了 L3 降本路由，你请求的模型可能被路由到等价 / 更经济的实际模型，响应头 `x-fflocore-selected-model` 可见。功能与质量对齐由运营方策略保证。

## 数据与安全

**Q：我的数据会被发到哪里？数据驻留如何保证？**
A：FFLOCore 全栈私有化部署在企业自有边界内。内容留存（如启用）落企业自有的 ClickHouse / 对象存储，数据不出私有边界。上游调用走企业配置的 provider 端点。

**Q：敏感数据（PII）会被保护吗？**
A：运营方可按组织配置 PII 脱敏策略，敏感信息在转发上游前脱敏，留存库只保存脱敏后版本。详见 [安全白皮书](security-whitepaper.md) 第 5 节。注意检测是纵深防御的一环、有边界，敏感数据仍应在客户端侧最小化。

**Q：能自带上游 API Key（BYOK）吗？**
A：支持。可按企业 / 租户自带上游凭证并按用量归因；运营方可强制 BYOK 以满足数据驻留要求。

**Q：是否符合 SOC2 / GDPR？**
A：FFLOCore 提供 SOC2 信任服务准则中**技术性控制**的强覆盖（逻辑访问、保密、处理完整性、隐私留存与处置）与 GDPR 被遗忘权机制。但产品本身不等同于已通过第三方审计认证——正式合规取证需企业结合自身制度完成。详见 [安全白皮书](security-whitepaper.md)。

## 运营与计费

**Q：FFLOCore 会向终端用户计费吗？**
A：不会。成本计量仅用于**企业对内的成本归因与预算管控**，不是面向终端用户出账的计费 / 订阅系统。

**Q：调用被限流（429）/ 预算超限（402）/ 拒绝（403）怎么办？**
A：`429` 读 `Retry-After` 头退避重试；`402` 等预算窗口重置或联系管理员提额；`403` 多为 key 停用或模型不在白名单，联系管理员。完整错误码语义见接入指南第 6 节。

**Q：遇到问题如何排查 / 找谁？**
A：向运营方提供失败请求的 `x-request-id`（响应头）与 HTTP 状态码，便于快速定位。

## 部署

**Q：怎么部署？需要什么环境？**
A：单镜像两套部署——Docker Compose（试点）或 Kubernetes/Helm（规模化）。必需 PostgreSQL，按需 Redis / ClickHouse / 对象存储 / Vault。详见 [私有化部署要求](deployment-requirements.md)。

**Q：能高可用吗？**
A：网关无状态可水平扩展，支持滚动升级与 SIGTERM 优雅排空；有状态依赖沿用企业既有的备份与灾备体系。
